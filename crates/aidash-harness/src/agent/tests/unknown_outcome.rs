//! A call whose outcome was lost is checked by Aidash's record, then by the Agent,
//! then by a person (ADR 0258).
use super::*;
use aidash_domain::agent_result::Recorded;

fn scripted(fixture: &mut Fixture, name: &str) -> Arc<Scripted> {
	let tool = Scripted::new(
		ToolSpec {
			name: name.into(),
			description: "Outcome fixture".into(),
			parameters: json!({"type":"object"}),
		},
		name,
	);
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.custom.insert(name.into(), tool.clone());
	state.capture_reconciliation = true;
	tool
}

fn with_reading_tool(fixture: &mut Fixture) {
	Arc::get_mut(&mut fixture.backend.0)
		.unwrap()
		.tools_by_alias
		.insert("record_query".into(), Advertised::builtin("record_query"));
}

/// The call `call-0` of `name`, whose worker stopped before it recorded an outcome.
fn left_unknown(fixture: &mut Fixture, name: &str, arguments: Value) -> String {
	respond(&mut fixture.run, vec![call("call-0", name, arguments)]);
	let key = format!("{}:0:0", fixture.run.id);
	fixture
		.backend
		.0
		.invocations
		.lock()
		.unwrap()
		.insert(key.clone(), ("UNCERTAIN".into(), None));
	key
}

fn journalled(fixture: &Fixture, key: &str) -> (String, Option<Value>) {
	fixture.backend.0.invocations.lock().unwrap()[key].clone()
}

fn prompts(fixture: &Fixture) -> usize {
	fixture
		.backend
		.0
		.reconciliation_prompts
		.lock()
		.unwrap()
		.len()
}

fn code_of(result: &Value) -> Option<String> {
	Recorded::read(result).and_then(|recorded| recorded.code().map(str::to_owned))
}

#[rstest]
#[tokio::test]
async fn the_agent_checks_with_the_reading_tool_it_holds(mut fixture: Fixture) {
	// Arrange: asking a person would be refused, so none is asked.
	let tool = scripted(&mut fixture, "record_write");
	with_reading_tool(&mut fixture);
	Arc::get_mut(&mut fixture.backend.0).unwrap().denied_action = Some("human.request");
	let key = left_unknown(&mut fixture, "record_write", json!({}));

	// Act
	advance_sources(&mut fixture).await.unwrap();

	// Assert
	assert_eq!(tool.invocations(), 0);
	assert_eq!(prompts(&fixture), 0);
	let (status, result) = journalled(&fixture, &key);
	assert_eq!(status, "COMPLETED");
	let result = result.unwrap();
	assert_eq!(result["status"], "uncertain", "{result}");
	assert_eq!(code_of(&result).as_deref(), Some("outcome_unknown"));
	assert!(result.to_string().contains("record_query"), "{result}");
}

#[rstest]
#[tokio::test]
async fn a_person_checks_when_the_reading_tool_is_absent(mut fixture: Fixture) {
	let tool = scripted(&mut fixture, "record_write");
	let key = left_unknown(&mut fixture, "record_write", json!({}));

	advance_sources(&mut fixture).await.unwrap();

	assert_eq!(tool.invocations(), 0);
	assert_eq!(prompts(&fixture), 1);
	assert_eq!(journalled(&fixture, &key).0, "UNCERTAIN");
}

#[rstest]
#[case::committed(CallRecord::Committed, 1, 0, None)]
#[case::nothing_committed(CallRecord::NothingCommitted, 0, 0, Some("not_committed"))]
#[case::the_record_cannot_tell(CallRecord::Unknown, 0, 1, None)]
#[tokio::test]
async fn aidash_s_record_is_read_first(
	mut fixture: Fixture,
	#[case] record: CallRecord,
	#[case] invocations: usize,
	#[case] asked: usize,
	#[case] code: Option<&str>,
) {
	// `goal_propose` is the Conductor's alone, and its contract asks for approval.
	fixture.run.agent_id = aidash_domain::tool::conductor::ID.into();
	let tool = scripted(&mut fixture, "goal_propose");
	// Only a scoped Run has an authority to ask for that approval.
	let backend = Arc::get_mut(&mut fixture.backend.0).unwrap();
	backend.scoped = true;
	backend.permit_tools = true;
	*backend.tool_call_approvals.get_mut().unwrap() =
		[ToolCallApproval::Approved { approval_id: None }].into();
	*tool.record.lock().unwrap() = record;
	*tool.outputs.lock().unwrap() = [json!({"goal":"Ship"})].into();
	// A call with arguments the tool refuses is answered before the record is read.
	let key = left_unknown(&mut fixture, "goal_propose", json!({"goal":"Ship"}));

	advance_sources(&mut fixture).await.unwrap();

	assert_eq!(tool.invocations(), invocations);
	assert_eq!(prompts(&fixture), asked);
	let (status, result) = journalled(&fixture, &key);
	assert_eq!(status == "UNCERTAIN", asked == 1, "{status}");
	assert_eq!(result.as_ref().and_then(code_of).as_deref(), code);
	// The record's own word that nothing ran stands.
	if code.is_some() {
		assert_eq!(result.unwrap()["status"], "failed");
	}
}

#[rstest]
#[tokio::test]
async fn a_restart_keeps_the_recorded_unknown_outcome(mut fixture: Fixture) {
	// Arrange: the worker records the result and stops before it saves the Run.
	let tool = scripted(&mut fixture, "record_write");
	with_reading_tool(&mut fixture);
	let key = left_unknown(&mut fixture, "record_write", json!({}));
	let before = fixture.run.clone();
	advance_sources(&mut fixture).await.unwrap();
	let recorded = journalled(&fixture, &key);
	fixture.run = before;

	// Act
	advance_sources(&mut fixture).await.unwrap();

	// Assert
	assert_eq!(tool.invocations(), 0);
	assert_eq!(prompts(&fixture), 0);
	assert_eq!(journalled(&fixture, &key), recorded);
	let answered = fixture
		.run
		.context
		.events()
		.find_map(|event| match event {
			ContextEvent::Tool { result, .. } => Some(result.clone()),
			_ => None,
		})
		.expect("the call is answered");
	assert_eq!(code_of(&answered).as_deref(), Some("outcome_unknown"));
}

/// What refuses a call on a retry cannot say that nothing ran, unless nothing was sent.
#[rstest]
#[case::first_attempt("write_note", false, "rejected")]
#[case::after_a_dispatched_attempt("write_note", true, "uncertain")]
#[case::a_read_changes_nothing("record_query", true, "rejected")]
#[tokio::test]
async fn a_refusal_after_a_dispatched_attempt_is_uncertain(
	mut fixture: Fixture,
	#[case] name: &str,
	#[case] dispatched: bool,
	#[case] status: &str,
) {
	// Arrange
	let tool = scripted(&mut fixture, name);
	tool.outputs.lock().unwrap().push_back(json!({}));
	tool.invalid_errors
		.lock()
		.unwrap()
		.push_back("The note is too long.".into());
	respond(&mut fixture.run, vec![call("call-0", name, json!({}))]);
	let key = format!("{}:0:0", fixture.run.id);
	if dispatched {
		// The worker stopped after it journaled the call.
		fixture
			.backend
			.0
			.invocations
			.lock()
			.unwrap()
			.insert(key.clone(), ("STARTED".into(), None));
	}

	// Act
	advance_sources(&mut fixture).await.unwrap();

	// Assert
	assert_eq!(tool.invocations(), 1);
	let result = journalled(&fixture, &key).1.unwrap();
	assert_eq!(result["status"], status, "{result}");
}
