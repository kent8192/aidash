//! Connection waits resume the exact unexecuted call under a fresh journal key.
use super::*;
use aidash_domain::approval_rules::ApprovalMode;
use aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND;
const RESOURCE: &str = "https://example.invalid";

fn setup(fixture: &mut Fixture, mode: Option<ApprovalMode>, mcp: bool) -> Arc<Scripted> {
	let mut tool = Scripted::tenant("crm");
	Arc::get_mut(&mut tool).unwrap().mcp = mcp;
	let state = Arc::get_mut(&mut fixture.backend.0).unwrap();
	state.custom.insert("crm".into(), tool.clone());
	state.scoped = true;
	state.permit_tools = true;
	state.approval_mode = mode;
	tool.connection_errors.lock().unwrap().push_back(
		aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired {
			resource: RESOURCE.into(),
		},
	);
	*tool.outputs.lock().unwrap() = [
		json!({"error":"connection_required","resource":RESOURCE}),
		json!({"ok":true}),
	]
	.into();
	*state.tool_call_approvals.lock().unwrap() = (0..3)
		.map(|_| ToolCallApproval::Approved { approval_id: None })
		.collect();
	respond(
		&mut fixture.run,
		vec![call("original", "crm", json!({"customer":"c-1"}))],
	);
	tool
}

#[rstest]
#[case::manual_http(ApprovalMode::Manual, false)]
#[case::auto_http(ApprovalMode::Auto, false)]
#[case::manual_mcp(ApprovalMode::Manual, true)]
#[case::auto_mcp(ApprovalMode::Auto, true)]
#[tokio::test]
async fn connection_wait_redispatches_the_unchanged_call_after_consent(
	mut fixture: Fixture,
	#[case] mode: ApprovalMode,
	#[case] mcp: bool,
) {
	let tool = setup(&mut fixture, Some(mode), mcp);
	advance_sources(&mut fixture).await.unwrap();
	let RunState::Waiting(wait) = &fixture.run.state else {
		panic!("must wait")
	};
	let WaitingState::Human {
		resume: ResumeState::ToolCall(resume),
		..
	} = wait.as_ref()
	else {
		panic!("must resume the call")
	};
	assert_eq!(resume.cursor, 0);
	assert_eq!(
		resume.response.tool_calls[0].arguments,
		json!({"customer":"c-1"})
	);
	let human = fixture.backend.0.human.lock().unwrap().clone().unwrap();
	assert_eq!(human.kind, CONNECTION_REQUEST_KIND);
	assert_eq!(
		serde_json::from_str::<Value>(&human.prompt).unwrap()["resource"],
		RESOURCE
	);
	assert_eq!(tool.invocations(), 1);
	assert!(
		fixture.backend.0.invocations.lock().unwrap().is_empty(),
		"a refusal is not cached as a tool result"
	);
	// A new worker reads only the durable typed pending state; tool JSON is never parsed.
	let pending = fixture.run.stored_pending().unwrap();
	let (state, recovery) =
		aidash_domain::run_state::decode(aidash_domain::RunPhase::Waiting, pending).unwrap();
	fixture.run.state = state;
	fixture.run.recovery = recovery;
	assert!(
		matches!(&fixture.run.state,RunState::Waiting(wait) if matches!(wait.as_ref(),WaitingState::Human {resume:ResumeState::ToolCall(state),..} if state.connection.as_ref().unwrap().cause.is_some()))
	);
	fixture
		.backend
		.0
		.human
		.lock()
		.unwrap()
		.as_mut()
		.unwrap()
		.response = Some(json!({"connected":true}));
	advance_sources(&mut fixture).await.unwrap();
	advance_sources(&mut fixture).await.unwrap();
	assert_eq!(tool.invocations(), 2);
	assert!(
		fixture.run.recovery.connection_refusals.is_empty(),
		"real successful retry clears the typed refusal"
	);
	let keys = tool.keys();
	assert_ne!(keys[0], keys[1], "the saved refusal must not be reused");
	assert!(keys[1].contains(":connection:1"));
	assert!(
		matches!(fixture.run.context.events().last(),Some(ContextEvent::Tool { call, result, .. }) if call.id == "original" && *result == done(json!({"ok":true})))
	);
}

#[rstest]
#[case::unavailable("connection_unavailable")]
#[case::remote("connection_remote_refused")]
#[tokio::test]
async fn other_connection_failures_are_not_replayed_or_turned_into_consent(
	mut fixture: Fixture,
	#[case] error: &str,
) {
	let tool = setup(&mut fixture, Some(ApprovalMode::Manual), false);
	tool.connection_errors.lock().unwrap().clear();
	let result = json!({"error":error,"resource":RESOURCE});
	*tool.outputs.lock().unwrap() = [result.clone()].into();
	advance_sources(&mut fixture).await.unwrap();
	assert!(fixture.backend.0.human.lock().unwrap().is_none());
	let Some(ContextEvent::Tool { result: actual, .. }) = fixture.run.context.events().last()
	else {
		panic!("the call is answered");
	};
	let typed = crate::agent::test_receipts::read(result.clone(), false);
	assert_eq!(*actual, json!(typed));
	assert_eq!(actual["status"], "uncertain");
}

fn unconnected_plugin() -> aidash_domain::agent_plugin::PluginTools {
	aidash_domain::agent_plugin::PluginTools {
		servers: vec![],
		findings: vec![aidash_domain::agent_plugin::PluginFinding {
			plugin: "acme".to_owned().try_into().unwrap(),
			finding: aidash_domain::agent_plugin::Finding {
				component: aidash_domain::agent_plugin::Component::Server("docs".into()),
				outcome: aidash_domain::agent_plugin::Outcome::Skipped,
				reason: aidash_domain::agent_plugin::Reason::ServerUnavailable,
				detail: "connection_required".into(),
			},
			connection: Some(
				aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired {
					resource: RESOURCE.into(),
				},
			),
		}],
	}
}

#[rstest]
#[case::http(false)]
#[case::mcp(true)]
#[tokio::test]
async fn a_successful_connection_shaped_body_clears_a_prior_refusal_without_wait_or_replay(
	mut fixture: Fixture,
	#[case] mcp: bool,
) {
	let tool = setup(&mut fixture, Some(ApprovalMode::Manual), mcp);
	tool.connection_errors.lock().unwrap().clear();
	let body = json!({"error":"connection_required","resource":RESOURCE});
	// An HTTP adapter marks a service's body as from outside; an MCP result has fixed fields.
	let receipt = if mcp {
		json!({"content":[],"structuredContent":body})
	} else {
		aidash_domain::agent_result::outside_body(body)
	};
	*tool.outputs.lock().unwrap() = [receipt.clone()].into();
	let shown = json!(crate::agent::test_receipts::read(receipt.clone(), false));
	assert_eq!(shown["status"], "done");
	seed_refusal(&mut fixture.run);
	advance_sources(&mut fixture).await.unwrap();
	assert_eq!(tool.invocations(), 1);
	assert!(fixture.backend.0.human.lock().unwrap().is_none());
	assert!(fixture.run.recovery.connection_refusals.is_empty());
	let Some(ContextEvent::Tool { result, .. }) = fixture.run.context.events().last() else {
		panic!("the call is answered");
	};
	assert_eq!(*result, shown.clone());
	assert!(
		fixture
			.backend
			.0
			.invocations
			.lock()
			.unwrap()
			.values()
			.any(|(status, result)| status == "COMPLETED"
				&& result.as_ref()
					== Some(&if mcp {
						serde_json::to_value(
							aidash_domain::agent_plugin::interaction::ToolRound::Complete(
								receipt.clone(),
							),
						)
						.unwrap()
					} else {
						shown.clone()
					}))
	);
	assert!(
		fixture
			.backend
			.0
			.writes
			.lock()
			.unwrap()
			.iter()
			.any(|(event, saved)| event == "execution.mcp_checkpoint"
				&& saved.recovery.connection_refusals.is_empty()),
		"real success must clear durably before its result is journaled"
	);
	assert!(aidash_application::connection_wait::failure_need(&fixture.run).is_none());
}

fn seed_refusal(run: &mut Run) {
	aidash_application::connection_wait::record_refusal(
		run,
		"crm",
		aidash_domain::agent_plugin::ConnectionCause::ConnectionRequired {
			resource: RESOURCE.into(),
		},
		vec![],
	);
}

#[rstest]
#[tokio::test]
async fn a_connection_success_checkpoint_failure_does_not_journal_the_result(mut fixture: Fixture) {
	let tool = setup(&mut fixture, Some(ApprovalMode::Manual), false);
	tool.connection_errors.lock().unwrap().clear();
	*tool.outputs.lock().unwrap() = [json!({"ok":true})].into();
	seed_refusal(&mut fixture.run);
	*fixture.backend.0.failing_save.lock().unwrap() = Some("execution.mcp_checkpoint");
	let error = advance_sources(&mut fixture).await.unwrap_err();
	assert!(matches!(error, Error::Unavailable(ref message) if message == "save failed"));
	assert_eq!(tool.invocations(), 1);
	assert!(
		fixture
			.backend
			.0
			.invocations
			.lock()
			.unwrap()
			.values()
			.all(|(status, _)| status == "STARTED"),
		"the successful effect remains reconcilable until its typed checkpoint commits"
	);
	assert!(
		!fixture
			.backend
			.0
			.calls
			.lock()
			.unwrap()
			.contains(&"invocation.finish")
	);
}
