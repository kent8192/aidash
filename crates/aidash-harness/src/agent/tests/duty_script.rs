//! A Duty's Router or Watcher runs as a Run without a model (#1011): its Task
//! completes from the script call's stdout, and no step ever reaches Thinking.
use super::*;
use aidash_domain::duties::scripts::{Invocation, Language, TaskScript};

const MARK: &str = "\u{1e}aidash-duty-script-output\n";

fn tool(name: &str) -> Arc<Scripted> {
	Scripted::new(
		ToolSpec {
			name: name.into(),
			description: "Fixture".into(),
			parameters: json!({"type":"object"}),
		},
		name,
	)
}

/// A script Run whose shell runs once and whose poll answers with `polled`.
fn script_run(fixture: &mut Fixture, polled: Vec<Value>) -> (Arc<Scripted>, Arc<Scripted>) {
	let operation = Uuid::new_v4();
	let shell = tool("shell");
	*shell.outputs.lock().unwrap() = [json!({"status":"running", "operation_id":operation})].into();
	let poll = tool("shell_poll");
	*poll.outputs.lock().unwrap() = polled
		.into_iter()
		.map(|mut page| {
			page["operation_id"] = json!(operation);
			page
		})
		.collect();
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.custom.insert("shell".into(), shell.clone());
	state.custom.insert("shell_poll".into(), poll.clone());
	state.duty_script = TaskScript::Script(Invocation {
		language: Language::Shell,
		source: "echo '{\"action\":\"drop\"}'".into(),
		stdin: r#"{"event":{"pr":7},"trigger":{"id":"t","kind":"webhook"},"open_tasks":[]}"#.into(),
	});
	(shell, poll)
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn a_duty_script_completes_its_task_from_the_calls_output_without_a_model(
	mut fixture: Fixture,
	#[case] review: bool,
) {
	// Arrange: the command runs, then the poll returns its output in two pages.
	let (shell, poll) = script_run(
		&mut fixture,
		vec![
			json!({"status":"completed","result":{"exit_code":0,"output":format!("{MARK}{{\"action\":"),"next_offset":40}}),
			json!({"status":"completed","result":{"exit_code":0,"output":"\"drop\"}\n"}}),
		],
	);
	if review {
		fixture
			.backend
			.0
			.pre_completion_outcomes
			.lock()
			.unwrap()
			.push_back(PreCompletionOutcome::CompletionReview {
				review_id: Uuid::new_v4(),
			});
		fixture
			.backend
			.0
			.completion_review_states
			.lock()
			.unwrap()
			.push_back(CompletionReviewDecisionState::Approved);
	}
	// Act: Ready, the call (which waits for its operation), the wake-up, the end.
	for _ in 0..4 {
		advance_sources(&mut fixture).await.unwrap();
	}
	if review {
		assert_eq!(fixture.run.phase(), RunPhase::Waiting);
		assert!(fixture.backend.0.published.lock().unwrap().is_empty());
		advance_sources(&mut fixture).await.unwrap();
	}
	// Assert
	assert_eq!(fixture.run.phase(), RunPhase::Completed);
	assert_eq!(fixture.backend.task_value().status, TaskStatus::Completed);
	assert_eq!(
		*fixture.backend.0.published.lock().unwrap(),
		vec!["{\"action\":\"drop\"}\n"]
	);
	assert!(fixture.backend.0.requests.lock().unwrap().is_empty());
	let calls = fixture.backend.calls();
	assert!(!calls.contains(&"provider.infer"), "{calls:?}");
	assert!(
		!calls.contains(&"home.output"),
		"a script publishes no text"
	);
	assert_eq!(shell.invocations(), 1);
	assert_eq!(poll.invocations(), 2);
	// The command carries the script and its stdin, and its key is the Run's own.
	let RunState::Completed(_) = &fixture.run.state else {
		panic!("completed");
	};
	assert!(
		!fixture
			.run
			.context
			.events()
			.any(|event| matches!(event, ContextEvent::Tool { .. })),
		"a script Run records no Model Turn or tool result for a model"
	);
	assert_eq!(
		fixture.backend.events().first().map(String::as_str),
		Some("execution.started")
	);
}

#[rstest]
#[tokio::test]
async fn a_duty_script_retries_only_completion_after_child_intervention(mut fixture: Fixture) {
	let (shell, poll) = script_run(
		&mut fixture,
		vec![
			json!({"status":"completed","result":{"exit_code":0,"output":format!("{MARK}{{\"action\":\"drop\"}}\n")}}),
		],
	);
	for _ in 0..3 {
		advance_sources(&mut fixture).await.unwrap();
	}
	let call = fixture.run.state.tool().unwrap();
	let receipt = call.wait_result.clone().expect("settled operation");
	let invocation = format!("{}:{}:{}", fixture.run.id, call.response_epoch, call.cursor);
	let mut previous_request = None;

	// The first answer arrives while the children still need attention.
	for _ in 0..2 {
		*fixture.backend.0.complete_error.lock().unwrap() = Some(Error::UnresolvedChildren);
		advance_sources(&mut fixture).await.unwrap();
		fixture.run = last_write(&fixture).1;
		let RunState::Waiting(wait) = &fixture.run.state else {
			panic!("expected a durable wait");
		};
		let WaitingState::Human {
			request_id,
			answer_by: None,
			resume: ResumeState::ToolCall(resume),
		} = wait.as_ref()
		else {
			panic!("expected a human wait with the script call");
		};
		assert_ne!(previous_request.replace(*request_id), Some(*request_id));
		assert_eq!(resume.wait_result.as_ref(), Some(&receipt));
		assert!(fixture.backend.0.published.lock().unwrap().is_empty());
		fixture
			.backend
			.0
			.human
			.lock()
			.unwrap()
			.as_mut()
			.unwrap()
			.response = Some(json!({"answer":"Check again"}));
		advance_sources(&mut fixture).await.unwrap();
	}
	advance_sources(&mut fixture).await.unwrap();

	assert_eq!(fixture.run.phase(), RunPhase::Completed);
	assert_eq!(
		*fixture.backend.0.published.lock().unwrap(),
		vec!["{\"action\":\"drop\"}\n"]
	);
	let journal = fixture.backend.0.invocations.lock().unwrap();
	assert_eq!(journal.len(), 1);
	assert_eq!(journal[&invocation].0, "COMPLETED");
	assert_eq!(shell.invocations(), 1);
	assert_eq!(poll.invocations(), 1);
}

#[rstest]
#[tokio::test]
async fn a_script_that_exits_unsuccessfully_fails_its_run_with_the_reason(mut fixture: Fixture) {
	script_run(
		&mut fixture,
		vec![
			json!({"status":"completed","result":{"exit_code":2,"output":format!(
				"{MARK}\n\u{1e}aidash-duty-script-error 2\nTraceback: KeyError 'pr'\n"
			)}}),
		],
	);
	for _ in 0..3 {
		advance_sources(&mut fixture).await.unwrap();
	}
	let error = advance_sources(&mut fixture).await.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("exited with code 2: Traceback: KeyError 'pr'"),
		"{error}"
	);
	assert!(fixture.backend.0.published.lock().unwrap().is_empty());
	assert!(fixture.backend.0.requests.lock().unwrap().is_empty());
}

#[rstest]
#[tokio::test]
async fn a_script_run_never_reaches_a_model(mut fixture: Fixture) {
	script_run(&mut fixture, vec![]);
	fixture.run.state = RunState::Thinking(ThinkingState::default());
	let error = advance_sources(&mut fixture).await.unwrap_err();
	assert!(error.to_string().contains("never calls a model"), "{error}");
	assert!(fixture.backend.0.requests.lock().unwrap().is_empty());
}

#[rstest]
#[tokio::test]
async fn an_agent_without_the_scripts_tool_fails_with_the_reason(mut fixture: Fixture) {
	Arc::get_mut(&mut fixture.backend.0).unwrap().duty_script = TaskScript::Script(Invocation {
		language: Language::Python,
		source: "print('[]')".into(),
		stdin: String::new(),
	});
	let error = advance_sources(&mut fixture).await.unwrap_err();
	assert!(
		error.to_string().contains("cannot run python scripts"),
		"{error}"
	);
	assert!(fixture.backend.0.requests.lock().unwrap().is_empty());
}

/// The input the bound `code_interpreter` accepts, as the server's `Python`
/// contract reads it: `code` is required and any other field is refused.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct PythonInput {
	idempotency_key: Uuid,
	code: String,
	expected_revision: i64,
	expected_session_id: Option<Uuid>,
	timeout_seconds: Option<u64>,
	wait_seconds: Option<u64>,
}

/// A bound `code_interpreter` that refuses input the real operation refuses,
/// then answers as `inner` is scripted to.
struct PythonTool {
	inner: Arc<Scripted>,
	codes: Mutex<Vec<String>>,
}

#[async_trait]
impl ExecutionTool for PythonTool {
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		crate::agent::test_receipts::read(receipt, replay_safe)
	}
	fn mcp_rounds(&self) -> bool {
		false
	}
	fn specification(&self) -> ToolSpec {
		self.inner.specification()
	}
	fn contract(&self) -> aidash_domain::tool::ToolContract {
		self.inner.contract()
	}
	fn external_target(&self) -> Option<String> {
		None
	}
	fn replay_safe(&self) -> bool {
		self.inner.replay_safe()
	}
	async fn invoke(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		input: Value,
		key: &str,
	) -> Result<Value> {
		let input: PythonInput =
			serde_json::from_value(input).map_err(|error| Error::Invalid(error.to_string()))?;
		self.codes.lock().unwrap().push(input.code);
		self.inner.invoke(outside, run, Value::Null, key).await
	}
}

/// A Python Router runs through `code_interpreter`, whose input names the
/// code `code` (#1011): the call is accepted and the Task completes.
#[rstest]
#[tokio::test]
async fn a_python_script_sends_its_code_as_the_python_operation_reads_it(mut fixture: Fixture) {
	// Arrange: the cell runs, then its poll returns the script's stdout.
	let operation = Uuid::new_v4();
	let cell = tool("code_interpreter");
	*cell.outputs.lock().unwrap() = [json!({"status":"running", "operation_id":operation})].into();
	let python = Arc::new(PythonTool {
		inner: cell,
		codes: Mutex::new(vec![]),
	});
	let poll = tool("python_poll");
	*poll.outputs.lock().unwrap() = [json!({
		"status":"completed",
		"operation_id":operation,
		"result":{"output":format!("{MARK}{{\"action\":\"drop\"}}\n")},
	})]
	.into();
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state
		.tools_by_alias
		.insert("code_interpreter".into(), python.clone());
	state.custom.insert("python_poll".into(), poll.clone());
	state.duty_script = TaskScript::Script(Invocation {
		language: Language::Python,
		source: "import json\nprint(json.dumps({'action': 'drop'}))\n".into(),
		stdin: r#"{"event":{"pr":7}}"#.into(),
	});
	// Act: Ready, the call (which waits for its operation), the wake-up, the end.
	for _ in 0..4 {
		advance_sources(&mut fixture).await.unwrap();
	}
	// Assert
	assert_eq!(fixture.run.phase(), RunPhase::Completed);
	assert_eq!(fixture.backend.task_value().status, TaskStatus::Completed);
	assert_eq!(
		*fixture.backend.0.published.lock().unwrap(),
		vec!["{\"action\":\"drop\"}\n"]
	);
	let codes = python.codes.lock().unwrap().clone();
	assert_eq!(codes.len(), 1, "{codes:?}");
	assert!(codes[0].contains("os.makedirs"), "{}", codes[0]);
	assert_eq!(poll.invocations(), 1);
	assert!(fixture.backend.0.requests.lock().unwrap().is_empty());
}

/// A script Task whose script went with its Duty fails at its first step and
/// never asks a model (#1011).
#[rstest]
#[tokio::test]
async fn a_script_task_whose_script_is_gone_fails_before_it_starts(mut fixture: Fixture) {
	// Arrange
	Arc::get_mut(&mut fixture.backend.0).unwrap().duty_script = TaskScript::Gone;
	// Act
	let error = advance_sources(&mut fixture).await.unwrap_err();
	// Assert
	assert_eq!(error.to_string(), TaskScript::GONE);
	assert!(!matches!(fixture.run.state, RunState::Thinking(_)));
	assert!(fixture.backend.0.requests.lock().unwrap().is_empty());
	assert!(
		!fixture
			.backend
			.events()
			.iter()
			.any(|event| event == "execution.started"),
		"{:?}",
		fixture.backend.events()
	);
	assert!(
		!fixture
			.run
			.context
			.events()
			.any(|event| matches!(event, ContextEvent::MemoryRecall { .. })),
		"a gone script recalls no memory"
	);
}

/// A script Run part way through its calls whose script went with its Duty
/// fails rather than run the rest as a model's calls, whether its Task still
/// shows it was a script Task or not (#1011).
#[rstest]
#[case::marked(TaskScript::Gone)]
#[case::unmarked(TaskScript::Model)]
#[tokio::test]
async fn a_script_run_whose_script_is_gone_mid_run_fails_without_a_call(
	mut fixture: Fixture,
	#[case] script: TaskScript,
) {
	// Arrange: the Run made its first call and has two left.
	let (shell, _) = script_run(&mut fixture, vec![]);
	Arc::get_mut(&mut fixture.backend.0).unwrap().duty_script = script;
	let tool_calls = (0..3)
		.map(|index| aidash_domain::provider::ToolCall {
			id: format!("{}{index}", aidash_domain::duties::scripts::CALL_PREFIX),
			name: "shell".into(),
			arguments: json!({"idempotency_key": Uuid::new_v4(), "command": "true", "expected_revision": 0}),
		})
		.collect();
	let mut state = ToolCallState {
		response: aidash_domain::provider::ModelResponse {
			tool_calls,
			usage_complete: true,
			..Default::default()
		},
		..Default::default()
	};
	state.advance(1);
	fixture.run.state = RunState::ToolCall(Box::new(state));
	// Act
	let error = advance_sources(&mut fixture).await.unwrap_err();
	// Assert
	assert_eq!(error.to_string(), TaskScript::GONE);
	assert_eq!(shell.invocations(), 0);
	assert!(fixture.backend.0.requests.lock().unwrap().is_empty());
	assert!(
		!fixture
			.run
			.context
			.events()
			.any(|event| matches!(event, ContextEvent::Tool { .. })),
		"no call is recorded as a model's"
	);
}

/// A Run made for one Script tool call, which ends with `end`.
fn script_tool_run(fixture: &mut Fixture, end: Result<Value>) {
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.duty_script = TaskScript::Tool(Uuid::new_v4());
	state.script_tool = Mutex::new(Some(end));
}

#[rstest]
#[tokio::test]
async fn a_script_tool_run_completes_with_the_calls_json_without_a_model(mut fixture: Fixture) {
	script_tool_run(&mut fixture, Ok(json!({"total":3})));
	advance_sources(&mut fixture).await.unwrap();
	assert_eq!(fixture.run.phase(), RunPhase::Completed);
	assert_eq!(
		*fixture.backend.0.published.lock().unwrap(),
		vec![r#"{"total":3}"#]
	);
	assert!(fixture.backend.0.requests.lock().unwrap().is_empty());
}

#[rstest]
#[tokio::test]
async fn a_script_tool_cannot_resume_as_a_duty_call(mut fixture: Fixture) {
	script_tool_run(&mut fixture, Ok(json!({"total":3})));
	*fixture.backend.0.complete_error.lock().unwrap() = Some(Error::UnresolvedChildren);
	assert!(matches!(
		advance_sources(&mut fixture).await,
		Err(Error::UnresolvedChildren)
	));
	assert!(fixture.backend.0.human.lock().unwrap().is_none());
	assert!(fixture.backend.0.published.lock().unwrap().is_empty());
}

#[rstest]
#[tokio::test]
async fn a_failed_script_tool_call_fails_its_run_with_the_reason(mut fixture: Fixture) {
	script_tool_run(&mut fixture, Err(Error::Invalid("no such report".into())));
	let error = advance_sources(&mut fixture).await.unwrap_err();
	assert_eq!(error.to_string(), "no such report");
	assert!(fixture.backend.0.published.lock().unwrap().is_empty());
}

#[rstest]
#[case::truncated(aidash_domain::capabilities::operations::OperationState::Completed,json!({"truncated":true}),"cut at the Runner")]
#[case::failed(aidash_domain::capabilities::operations::OperationState::Failed,json!({"error":{"code":"STOPPED","message":"time limit"}}),"STOPPED: time limit")]
#[tokio::test]
async fn projected_receipts_refuse_incomplete_script_output(
	mut fixture: Fixture,
	#[case] state: aidash_domain::capabilities::operations::OperationState,
	#[case] mut data: Value,
	#[case] reason: &str,
) {
	use aidash_domain::capabilities::operations::{MountedFile, projection::OperationView};
	struct Preview;
	#[async_trait]
	impl aidash_application::ports::capabilities::projection::OutputReader for Preview {
		fn read_bytes(&self) -> Result<usize> {
			Ok(4096)
		}
		async fn read(&mut self, _: &MountedFile) -> Result<Vec<u8>> {
			panic!("inline preview")
		}
	}
	data["preview"] = json!(format!("{MARK}partial"));
	data["exit_code"] = json!(2);
	let result = aidash_application::capabilities::projection::result(
		&mut Preview,
		&OperationView {
			id: Uuid::new_v4(),
			area_id: Uuid::nil(),
			kind: "shell",
			state,
			generation: 1,
			revision: 1,
			epoch: 1,
			policy_revision: 1,
			input: &json!({}),
			result: &data,
		},
		0,
	)
	.await
	.unwrap();
	script_run(&mut fixture, vec![json!(result)]);
	for _ in 0..3 {
		advance_sources(&mut fixture).await.unwrap();
	}
	let error = advance_sources(&mut fixture).await.unwrap_err();
	assert!(error.to_string().contains(reason), "{error}");
	assert!(fixture.backend.0.published.lock().unwrap().is_empty());
}
