use super::*;
use rstest::rstest;
#[rstest]
#[case::claim("claim")]
#[case::transition("transition")]
#[case::terminal("run_message_terminal_transition")]
#[case::complete("run_message_complete")]
#[case::verdict("goal_verdict")]
#[case::create("create_task")]
#[case::delegate("delegate")]
#[case::message("message")]
#[case::output("run_message_output")]
#[case::event("event")]
fn effect_commands_use_the_durable_replay_journal(#[case] operation: &str) {
	assert!(prepare(operation, &json!({"key":"id"})).unwrap().mutation);
}
#[rstest]
#[case::task("task")]
#[case::snapshot("snapshot")]
#[case::record("thread_record")]
#[case::chunk("thread_record_chunk")]
#[case::children("thread_children")]
#[case::unknown("unknown")]
fn reads_and_unknown_commands_do_not_enter_the_mutation_journal(#[case] operation: &str) {
	assert!(!prepare(operation, &json!({})).unwrap().mutation);
}
#[rstest]
#[case::absent(json!({}),"transition:null")]
#[case::revision(json!({"revision":7}),"transition:7")]
#[case::named(json!({"key":"saved","revision":7}),"transition:saved")]
fn replay_keys_retain_the_original_operation_and_revision_namespace(
	#[case] data: Value,
	#[case] expected: &str,
) {
	assert_eq!(prepare("transition", &data).unwrap().request_key, expected);
}
#[rstest]
#[case::empty(json!({"key":""}),"invalid command key")]
#[case::overlong(json!({"key":"a".repeat(513)}),"invalid command key")]
fn named_keys_keep_the_existing_byte_bound(#[case] data: Value, #[case] message: &str) {
	assert!(matches!(prepare("message",&data),Err(Error::Invalid(saved)) if saved==message));
}
#[rstest]
#[case::missing(json!({}))]
#[case::non_string(json!({"key":3}))]
fn delegation_requires_an_explicit_string_key(#[case] data: Value) {
	assert!(
		matches!(prepare("delegate",&data),Err(Error::Invalid(message)) if message=="missing command key")
	);
}
#[rstest]
fn identical_goal_text_at_a_new_revision_has_a_distinct_command_identity() {
	let mut data = json!({
		"key": "verdict", "run_id": Uuid::from_u128(1),
		"verdict": {"response_epoch": 2, "goal": "Review the report"},
		"goal_revision": 1
	});
	let first = prepare("goal_verdict", &data).unwrap();
	data["verdict"]["judged_at"] = json!("later");
	assert_eq!(prepare("goal_verdict", &data).unwrap().digest, first.digest);
	data["goal_revision"] = json!(3);
	assert_ne!(prepare("goal_verdict", &data).unwrap().digest, first.digest);
}

#[rstest]
fn metadata_digest_retains_the_original_serialized_input() {
	let metadata = prepare("message", &json!({"key":"id","content":"saved"})).unwrap();
	assert_eq!(
		metadata.digest,
		"sha256:732e5dd0fa199cd7109a48cacc901b120ca35324c17242ad9d13419e80183303"
	);
	assert_ne!(
		metadata.digest,
		prepare("message", &json!({"key":"id","content":"changed"}))
			.unwrap()
			.digest
	);
}
/// The answer to a failure notice can be lost. The sender reads the Task again
/// before it resends, and the Home has moved its revision on by then.
#[rstest]
fn a_resent_end_of_an_attempt_is_the_same_request() {
	let first = json!({
		"key":"settlement","run_id":Uuid::from_u128(1),"revision":7,"status":"FAILED","keys":[],
		"through_seq":2,"settlement_version":3,"settlement":{"id":"settlement"}
	});
	let sent = prepare("run_message_terminal_transition", &first).unwrap();
	let mut again = first.clone();
	again["revision"] = json!(8);
	again["through_seq"] = json!(3);
	let resent = prepare("run_message_terminal_transition", &again).unwrap();
	assert_eq!(resent.request_key, sent.request_key);
	assert_eq!(resent.digest, sent.digest);
	let mut other = first;
	other["status"] = json!("CANCELLED");
	let other = prepare("run_message_terminal_transition", &other).unwrap();
	assert_ne!(other.digest, sent.digest);
}
#[rstest]
#[case::human("human:", true)]
#[case::subject("subject-human:tenant:", true)]
#[case::wrong("human:other:", false)]
fn scoped_input_keys_bind_to_the_current_run(#[case] prefix: &str, #[case] permitted: bool) {
	let run = Uuid::from_u128(1);
	let key = if prefix == "human:other:" {
		format!("{prefix}key")
	} else {
		format!("{prefix}{run}:key")
	};
	assert_eq!(require_input_key(&key, run).is_ok(), permitted);
}

#[test]
fn personal_connection_calls_require_their_logical_key_and_listing_is_a_read() {
	assert!(prepare("mcp.connection_call", &json!({"key":"unrelated"})).is_err());
	assert!(prepare("mcp.connection_call", &json!({"idempotency_key":""})).is_err());
	let metadata = prepare(
		"mcp.connection_call",
		&json!({"idempotency_key":"logical-call"}),
	)
	.unwrap();
	assert!(metadata.mutation);
	assert_eq!(metadata.request_key, "mcp.connection_call:logical-call");
	assert!(!prepare("mcp.connection_list", &json!({})).unwrap().mutation);
}

#[test]
fn a_tools_own_fallback_shaped_result_never_becomes_a_control_outcome() {
	use super::connections::{Outcome, retryable};
	for literal in [
		json!({"outcome":"not_personal"}),
		json!({"error":"connection_required","resource":"https://mcp.example/tools"}),
		Value::Null,
	] {
		let wire = json!({"outcome":"result","result":literal});
		assert!(!retryable(&wire));
		let received: Outcome = serde_json::from_value(wire).unwrap();
		assert!(matches!(received, Outcome::Result { result } if result == literal));
	}
	assert!(retryable(&json!({"outcome":"not_personal"})));
	assert!(retryable(
		&json!({"outcome":"connection","cause":{"error":"connection_required","resource":"https://mcp.example/tools"}})
	));
}

#[rstest]
#[case::assign("task_assign", "task_assign", true)]
#[case::goal_edit("child_goal", "task_delegate", true)]
#[case::request("connection_request", "connection_request", true)]
#[case::amend("memory_amend", "memory_amend", true)]
#[case::search("thread_search", "thread_search", false)]
#[case::list("memory_list", "memory_list", false)]
#[case::grep("memory_grep", "memory_grep", false)]
#[case::read("memory_read", "memory_read", false)]
fn home_forwarded_tools_check_their_own_tool_and_only_writes_enter_the_journal(
	#[case] operation: &str,
	#[case] tool: &str,
	#[case] mutation: bool,
) {
	assert_eq!(builtin(operation), Some(tool));
	assert!(requested(operation));
	assert_eq!(
		prepare(operation, &json!({"key":"id"})).unwrap().mutation,
		mutation
	);
}

#[rstest]
#[case::assign("task_assign")]
#[case::goal_edit("child_goal")]
#[case::request("connection_request")]
#[case::amend("memory_amend")]
fn home_forwarded_writes_require_an_explicit_string_key(#[case] operation: &str) {
	assert!(
		matches!(prepare(operation,&json!({})),Err(Error::Invalid(message)) if message=="missing command key")
	);
}

#[rstest]
fn an_outbound_request_is_a_keyed_mutation_checked_as_the_tool_the_run_called() {
	assert!(
		prepare("outbound_request", &json!({"key":"id"}))
			.unwrap()
			.mutation
	);
	assert!(matches!(
		prepare("outbound_request", &json!({})),
		Err(Error::Invalid(message)) if message == "missing command key"
	));
	assert!(
		!prepare("outbound_read", &json!({"id":"x"}))
			.unwrap()
			.mutation
	);
	assert_eq!(builtin("outbound_request"), Some("outbound_get"));
	assert_eq!(builtin("outbound_read"), Some("outbound_get"));
}

#[rstest]
#[case::complete("run_message_complete", json!({}), true)]
#[case::transition_failed("transition", json!({"status":"FAILED"}), true)]
#[case::transition_completed("transition", json!({"status":"COMPLETED"}), true)]
#[case::transition_cancelled("transition", json!({"status":"CANCELLED"}), true)]
#[case::transition_abandoned("transition", json!({"status":"ABANDONED"}), true)]
#[case::transition_running("transition", json!({"status":"RUNNING"}), false)]
#[case::transition_open("transition", json!({"status":"OPEN"}), false)]
#[case::transition_missing("transition", json!({}), false)]
#[case::terminal_failed("run_message_terminal_transition", json!({"status":"FAILED"}), true)]
#[case::terminal_cancelled("run_message_terminal_transition", json!({"status":"CANCELLED"}), true)]
#[case::terminal_running("run_message_terminal_transition", json!({"status":"RUNNING"}), false)]
#[case::terminal_invalid("run_message_terminal_transition", json!({"status":"UNKNOWN"}), false)]
#[case::task_read("task", json!({}), false)]
#[case::message("message", json!({"key":"k","content":"x"}), false)]
#[case::claim("claim", json!({"revision":1}), false)]
#[case::verdict("goal_verdict", json!({"key":"k"}), false)]
fn only_terminal_ending_operations_qualify_for_ended_grant_replay(
	#[case] operation: &str,
	#[case] data: Value,
	#[case] expected: bool,
) {
	assert_eq!(is_terminal_ending(operation, &data), expected);
}
