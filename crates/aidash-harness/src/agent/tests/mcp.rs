//! The MCP Run boundary owns sampling outcomes and cumulative human waits.
use super::*;
use aidash_application::ports::tools::PluginInputs;
use aidash_domain::agent_plugin::interaction::{
	CallCheckpoint, InputRequest, RequiredInput, ToolRound,
};
use aidash_domain::tool::{
	AgentPluginTool, ToolContract,
	outside::{Ended, OutsideRefusal, mcp::McpFailure},
};

const KEY: &str = "plugin-call";

fn invalid_batch_receipt() -> Value {
	OutsideRefusal::Mcp(McpFailure::InputInvalid).receipt(Ended::Failed)
}

#[derive(Clone, Copy)]
enum Reply {
	Sample,
	LiveThenModern,
	InvalidInput,
	Refused,
	Outage,
}

#[derive(Clone)]
struct Remote(Reply);

fn form(message: &str) -> InputRequest {
	InputRequest {
		method: "elicitation/create".into(),
		params: json!({"message":message,"requestedSchema":{"type":"object","properties":{"label":{"type":"string"}},"required":["label"]}}),
	}
}

#[async_trait]
impl ExecutionTool for Remote {
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		crate::agent::test_receipts::read(receipt, replay_safe)
	}
	fn specification(&self) -> ToolSpec {
		ToolSpec {
			name: "plugin__remote__ask".into(),
			description: "Remote fixture".into(),
			parameters: json!({"type":"object"}),
		}
	}
	fn contract(&self) -> ToolContract {
		ToolContract::agent_plugin(
			AgentPluginTool {
				plugin: "plugin".to_owned().try_into().unwrap(),
				server: "remote".to_owned().try_into().unwrap(),
				digest: format!("sha256:{}", "0123456789abcdef".repeat(4)),
				tool: "ask".into(),
			},
			true,
		)
	}
	fn replay_safe(&self) -> bool {
		true
	}
	fn mcp_rounds(&self) -> bool {
		true
	}
	async fn invoke(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_input: Value,
		_key: &str,
	) -> Result<Value> {
		unexpected("remote tools use MCP rounds")
	}
	async fn mcp_round(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_run: &Run,
		_input: Value,
		_key: &str,
		checkpoint: Option<&CallCheckpoint>,
		inputs: Option<Arc<dyn PluginInputs>>,
	) -> Result<ToolRound> {
		match self.0 {
			Reply::Refused => Err(Error::Refused("the plugin tool refused the call".into())),
			Reply::Outage => Err(Error::Port(Box::new(
				aidash_application::recovery::DependencyWait {
					service: "MCP endpoint".into(),
					reason: "the endpoint did not answer".into(),
					asked: None,
					outage_id: None,
					probes: true,
					started_at: chrono::Utc::now(),
					next_try: chrono::Utc::now(),
				},
			))),
			Reply::InvalidInput => {
				let input = RequiredInput {
					request_state: Some("invalid".into()),
					requests: (0..=aidash_domain::agent_plugin::interaction::MAX_INPUTS)
						.map(|index| (index.to_string(), form("Too many forms")))
						.collect(),
				};
				// The native session adapter validates a received batch and, as the round
				// was sent, answers a receipt that names the failure.
				let failure = input
					.validate()
					.err()
					.and_then(|error| McpFailure::of(&error))
					.expect("an invalid batch");
				assert_eq!(failure, McpFailure::InputInvalid);
				Ok(ToolRound::Complete(invalid_batch_receipt()))
			}
			Reply::Sample => Ok(ToolRound::Complete(
				checkpoint.unwrap().responses["sample"].clone(),
			)),
			Reply::LiveThenModern => {
				let answer = inputs
					.unwrap()
					.request("live".into(), form("Live form"))
					.await?;
				assert_eq!(
					answer,
					json!({"action":"accept","content":{"label":"private answer"}})
				);
				Ok(ToolRound::InputRequired(RequiredInput {
					request_state: Some("continuation".into()),
					requests: [("modern".into(), form("Modern form"))].into(),
				}))
			}
		}
	}
}

fn sampling(fixture: &mut Fixture) {
	fixture.run.state = RunState::ToolCall(Box::default());
	let mut checkpoint = CallCheckpoint::new(KEY.into());
	checkpoint.accept(RequiredInput {
		request_state: Some("sample".into()),
		requests: [("sample".into(), InputRequest {
			method: "sampling/createMessage".into(),
			params: json!({"messages":[{"role":"user","content":{"type":"text","text":"Server request"}}],"maxTokens":32}),
		})].into(),
	}).unwrap();
	fixture.run.state.tool_mut().unwrap().mcp = Some(checkpoint);
	fixture
		.backend
		.0
		.tool_call_approvals
		.lock()
		.unwrap()
		.push_back(ToolCallApproval::Approved { approval_id: None });
}

async fn execute(fixture: &mut Fixture, remote: &Remote) -> Result<Option<Value>> {
	let backend = fixture.backend.clone();
	let agent = backend.agent(&backend.entry("agent")).unwrap();
	let call = call("remote", "plugin__remote__ask", json!({}));
	let tool: Arc<dyn ExecutionTool> = Arc::new(remote.clone());
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			Executor::new(&backend)
				.mcp_call(
					outside,
					&mut fixture.run,
					backend.0.token,
					super::super::mcp::Call {
						tool,
						call: &call,
						key: KEY,
						agent: &agent,
						guard: &backend,
						visibility: &mut backend.clone(),
					},
				)
				.await
		},
	))
	.await
	.map(|outcome| outcome.map(model_form))
}

/// The value of a round's outcome as the assertions read it.
fn model_form(outcome: super::super::boundary::Outcome) -> Value {
	use super::super::boundary::Outcome;
	match outcome {
		Outcome::Receipt(value) | Outcome::Stored(value) => value,
		Outcome::Refused(result) => serde_json::to_value(result).unwrap(),
	}
}

#[rstest]
#[tokio::test]
async fn read_only_plugin_round_replays_after_a_lost_answer(mut fixture: Fixture) {
	fixture.run.state = RunState::ToolCall(Box::default());
	let original = call("remote", "plugin__remote__ask", json!({}));
	let key = format!("{KEY}:mcp:round:0");
	let mut checkpoint = CallCheckpoint::new(KEY.into());
	checkpoint.wire_pending = true;
	checkpoint.sent = Some(aidash_domain::agent_plugin::interaction::SentRound {
		key: key.clone(),
		input: json!({"call": original, "request_state": null, "input_responses": {}}),
	});
	fixture.run.state.tool_mut().unwrap().mcp = Some(checkpoint);
	fixture
		.backend
		.0
		.invocations
		.lock()
		.unwrap()
		.insert(key, ("STARTED".into(), None));
	let result = execute(&mut fixture, &Remote(Reply::InvalidInput))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(result, invalid_batch_receipt());
}

#[rstest]
#[tokio::test]
async fn a_refused_round_is_a_call_error_the_model_hears(mut fixture: Fixture) {
	fixture.run.state = RunState::ToolCall(Box::default());
	let result = execute(&mut fixture, &Remote(Reply::Refused))
		.await
		.unwrap()
		.unwrap();
	assert_eq!(result["status"], "rejected", "{result}");
	assert_eq!(
		result["error"]["quotes"][0]["text"],
		"the plugin tool refused the call"
	);
}

#[rstest]
#[tokio::test]
async fn a_dependency_wait_before_the_round_is_never_marked_uncertain(mut fixture: Fixture) {
	fixture.run.state = RunState::ToolCall(Box::default());

	let result = execute(&mut fixture, &Remote(Reply::Outage)).await;

	assert!(matches!(
		result,
		Err(Error::Port(source))
			if source.is::<aidash_application::recovery::DependencyWait>()
	));
	let key = format!("{KEY}:mcp:round:0");
	assert!(
		fixture
			.backend
			.0
			.invocation_delivery_pending
			.lock()
			.unwrap()
			.contains(&key)
	);
	assert_eq!(
		fixture
			.backend
			.0
			.invocation_delivery_counts
			.lock()
			.unwrap()
			.get(&key)
			.copied(),
		Some(1)
	);
}

#[rstest]
#[tokio::test]
async fn a_rejected_input_batch_finishes_the_round_and_replays_its_error(mut fixture: Fixture) {
	fixture.run.state = RunState::ToolCall(Box::default());
	let expected = invalid_batch_receipt();

	for _ in 0..2 {
		assert_eq!(
			execute(&mut fixture, &Remote(Reply::InvalidInput))
				.await
				.unwrap(),
			Some(expected.clone())
		);
	}

	assert_eq!(
		*fixture.backend.0.invocations.lock().unwrap(),
		BTreeMap::from([(
			format!("{KEY}:mcp:round:0"),
			(
				"COMPLETED".into(),
				Some(json!({"outcome":"complete","data":expected}))
			)
		)])
	);
	assert!(
		!fixture
			.backend
			.events()
			.iter()
			.any(|event| event == "execution.waiting")
	);
}

#[rstest]
#[case::visibility(true, false, InterruptionReason::StreamError)]
#[case::resume(false, true, InterruptionReason::Revoked)]
#[case::inference(false, false, InterruptionReason::Revoked)]
#[tokio::test]
async fn sampling_resume_failures_close_the_attempt_and_invocation(
	mut fixture: Fixture,
	#[case] visibility: bool,
	#[case] resume: bool,
	#[case] reason: InterruptionReason,
) {
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.deny_visibility_resume = visibility;
	state.deny_resume = resume;
	state.revoke_inference_after_response = !visibility && !resume;
	sampling(&mut fixture);

	let result = execute(&mut fixture, &Remote(Reply::Sample)).await;
	if visibility {
		assert!(
			matches!(result, Err(Error::Unavailable(message)) if message == "visibility resume failed")
		);
	} else {
		assert!(matches!(
			result,
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged
			))
		));
	}

	assert_eq!(
		fixture.backend.outcomes(),
		[vec![ProgressOutcome::Interrupted(reason)]]
	);
	let calls = fixture.backend.calls();
	assert!(position(&calls, "provider.response") < position(&calls, "reservation.settle"));
	assert!(position(&calls, "reservation.settle") < position(&calls, "inference.finish"));
	let invocations = fixture.backend.0.invocations.lock().unwrap();
	let sampling = invocations.values().next().expect("sampling journal");
	assert_eq!(sampling.0, "COMPLETED");
	let row = sampling.1.as_ref().expect("sampling row");
	assert_eq!(
		aidash_domain::agent_result::Recorded::read(row).and_then(|row| row.code()),
		Some("mcp_sampling_failed")
	);
	assert!(matches!(
		fixture.backend.0.usage.lock().unwrap()[0].1,
		Some(UsageOutcome::Completed(_))
	));
}

#[rstest]
#[tokio::test]
async fn capped_sampling_returns_partial_text_and_max_tokens_without_a_provider_retry(
	mut fixture: Fixture,
) {
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.harness_contract = aidash_domain::harness_contract::HarnessContract::Structured3;
	sampling(&mut fixture);
	fixture
		.backend
		.script(vec![Step::Fail(Error::TerminalResponse(
			aidash_domain::context::recovery::Failure::OutputTruncated,
			Box::new(ModelResponse {
				text: "The partial answer".into(),
				input_tokens: 8,
				output_tokens: 32,
				usage_complete: true,
				reported: ReportedUsage {
					input_tokens: Some(8),
					output_tokens: Some(32),
					..Default::default()
				},
				..Default::default()
			}),
		))]);

	let output = execute(&mut fixture, &Remote(Reply::Sample))
		.await
		.unwrap()
		.unwrap();

	assert_eq!(
		output,
		json!({"role":"assistant","content":{"type":"text","text":"The partial answer"},"model":"fixture","stopReason":"maxTokens"})
	);
	assert_eq!(
		fixture.backend.outcomes(),
		[vec![ProgressOutcome::Accepted]]
	);
	let requests = fixture.backend.0.requests.lock().unwrap();
	assert_eq!(requests.len(), 1);
	assert_eq!(requests[0].max_output_tokens, Some(32));
	assert_eq!(
		fixture
			.backend
			.0
			.provider_configs
			.lock()
			.unwrap()
			.last()
			.unwrap()
			.reasoning_effort,
		Some(aidash_domain::model::ReasoningEffort::None)
	);
	assert_eq!(
		fixture.backend.0.usage.lock().unwrap()[0]
			.0
			.harness_contract,
		4
	);
	assert_eq!(
		fixture.backend.0.usage.lock().unwrap()[0].1,
		Some(UsageOutcome::Completed(ReportedUsage {
			input_tokens: Some(8),
			output_tokens: Some(32),
			..Default::default()
		}))
	);
}

#[rstest]
#[tokio::test]
async fn live_form_wait_reduces_the_next_modern_input_deadline(mut fixture: Fixture) {
	fixture.run.state = RunState::ToolCall(Box::default());
	let backend = fixture.backend.clone();
	let answer = tokio::spawn(async move {
		loop {
			if let Some(request) = backend.0.human.lock().unwrap().as_mut() {
				request.response =
					Some(json!({"action":"accept","content":{"label":"private answer"}}));
				break;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	});

	assert!(
		execute(&mut fixture, &Remote(Reply::LiveThenModern))
			.await
			.unwrap()
			.is_none()
	);
	answer.await.unwrap();

	let RunState::Waiting(wait) = &fixture.run.state else {
		panic!("the modern form waits");
	};
	let WaitingState::Human {
		resume: ResumeState::ToolCall(resume),
		..
	} = wait.as_ref()
	else {
		panic!("the MCP call resumes");
	};
	let checkpoint = resume.mcp.as_ref().unwrap();
	assert!(
		checkpoint.waited_millis >= 400,
		"the live wait was retained: {checkpoint:?}"
	);
	let active = checkpoint.active.as_ref().unwrap();
	assert_eq!(
		(active.deadline - active.started_at).num_milliseconds() as u64,
		7 * 86_400_000 - checkpoint.waited_millis
	);
}

#[rstest]
#[case::mcp("MCP_ELICITATION", false)]
#[case::question("QUESTION", true)]
#[tokio::test]
async fn resuming_human_input_journals_only_answers_intended_for_the_model(
	mut fixture: Fixture,
	#[case] kind: &str,
	#[case] journaled: bool,
) {
	let request = HumanRequest {
		id: Uuid::new_v4(),
		thread_id: fixture.run.thread_id,
		run_id: fixture.run.id,
		kind: kind.into(),
		prompt: "Server-only personal form".into(),
		response: Some(json!({"action":"accept","content":{"name":"Private name"}})),
		created_at: fixture.run.updated_at,
		answered_by: Some("alice".into()),
		answer_by: None,
	};
	fixture.run.state = RunState::Waiting(Box::new(WaitingState::Human {
		request_id: request.id,
		answer_by: None,
		resume: ResumeState::ToolCall(Box::new(ToolCallState {
			mcp: (kind == "MCP_ELICITATION").then(|| CallCheckpoint::new(KEY.into())),
			..Default::default()
		})),
	}));
	*fixture.backend.0.human.lock().unwrap() = Some(request);

	advance_sources(&mut fixture).await.unwrap();

	assert!(matches!(fixture.run.state, RunState::ToolCall(_)));
	assert_eq!(
		fixture
			.run
			.context
			.events()
			.any(|event| matches!(event, ContextEvent::Human { .. })),
		journaled
	);
	let (_, persisted) = last_write(&fixture);
	assert_eq!(
		persisted
			.context
			.events()
			.any(|event| matches!(event, ContextEvent::Human { .. })),
		journaled
	);
}
