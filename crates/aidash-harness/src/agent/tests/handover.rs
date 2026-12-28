//! A Browser Handover waits for its person for the time its tool announced, whatever their
//! Answer Deadline, then the system closes it as not finished (ADR 0163).
use super::approvals::human_request_tool;
use super::*;
use aidash_domain::approval_rules::ApprovalMode;
use aidash_domain::browser::{HANDOVER_REQUEST_KIND, HandoverPrompt};
use chrono::{DateTime, Duration, Utc};

const REASON: &str = "X にログインしてください";

/// The Run's model hands over the browser; the tool announces a wait until `by`.
fn hands_over(fixture: &mut Fixture, answer_deadline: Option<i64>, by: DateTime<Utc>) -> Uuid {
	let tool = human_request_tool(fixture, Some(ApprovalMode::Manual));
	let request = Uuid::from_u128(0x1180);
	*tool.outputs.lock().unwrap() = [json!(aidash_domain::browser::HandoverReceipt::new(
		request, by
	))]
	.into();
	Arc::get_mut(&mut fixture.backend.0)
		.unwrap()
		.answer_deadline = answer_deadline;
	respond(
		&mut fixture.run,
		vec![call("call-0", "human_request", json!({"reason": REASON}))],
	);
	request
}

/// The handover request `request`, as the Run's Home holds it.
fn journal(fixture: &Fixture, request: Uuid, response: Option<Value>) {
	*fixture.backend.0.human.lock().unwrap() = Some(HumanRequest {
		id: request,
		thread_id: fixture.run.thread_id,
		run_id: fixture.run.id,
		kind: HANDOVER_REQUEST_KIND.into(),
		prompt: serde_json::to_string(&HandoverPrompt {
			reason: REASON.into(),
			run_id: fixture.run.id.to_string(),
			scratch_space_id: "space".into(),
			screen_token: "screen-token".into(),
		})
		.unwrap(),
		answered_by: response.as_ref().map(|_| "alice".into()),
		response,
		created_at: fixture.run.updated_at,
		answer_by: None,
	});
}

fn waits(fixture: &mut Fixture, request: Uuid, answer_by: DateTime<Utc>) {
	fixture.run.state = RunState::Waiting(Box::new(WaitingState::Human {
		request_id: request,
		answer_by: Some(answer_by),
		resume: ResumeState::Thinking(ThinkingState::default()),
	}));
}

/// The question and answer the model reads once the Run continues.
fn heard(run: &Run) -> (String, Value) {
	let Some(ContextEvent::Human {
		request, response, ..
	}) = run.context.events().last()
	else {
		panic!("the answer is in the Context");
	};
	(request.clone(), response.clone())
}

#[rstest]
#[tokio::test]
async fn the_wait_is_the_one_the_tool_announced_not_the_persons_answer_deadline(
	mut fixture: Fixture,
) {
	// Arrange
	let by = Utc::now() + Duration::minutes(30);
	hands_over(&mut fixture, Some(60), by);

	// Act
	advance_sources(&mut fixture).await.unwrap();

	// Assert
	let RunState::Waiting(waiting) = &fixture.run.state else {
		panic!("the Run waits, not {:?}", fixture.run.phase());
	};
	let WaitingState::Human { answer_by, .. } = waiting.as_ref() else {
		panic!("the Run waits for a human, not {waiting:?}");
	};
	assert_eq!(*answer_by, Some(by));
}

#[rstest]
#[tokio::test]
async fn a_wait_that_ran_out_is_closed_as_not_finished_and_the_model_reads_no_token(
	mut fixture: Fixture,
) {
	// Arrange
	let request = Uuid::from_u128(0x1180);
	journal(&fixture, request, None);
	waits(&mut fixture, request, Utc::now() - Duration::seconds(1));

	// Act
	advance_sources(&mut fixture).await.unwrap();

	// Assert
	let stored = fixture.backend.0.human.lock().unwrap().clone().unwrap();
	assert_eq!(stored.response, Some(json!({"done": false})));
	assert_eq!(stored.answered_by.as_deref(), Some("system"));
	assert_eq!(fixture.run.phase(), RunPhase::Thinking);
	let (request, response) = heard(&fixture.run);
	assert_eq!(request, REASON);
	assert_eq!(response["done"], false);
	assert!(
		response["message"]
			.as_str()
			.is_some_and(|message| message.contains("人がブラウザの操作を終えませんでした"))
	);
	assert!(!format!("{request}{response}").contains("screen-token"));
}

#[rstest]
#[tokio::test]
async fn a_person_who_finished_is_told_so(mut fixture: Fixture) {
	// Arrange
	let request = Uuid::from_u128(0x1180);
	journal(&fixture, request, Some(json!({"done": true})));
	waits(&mut fixture, request, Utc::now() + Duration::minutes(10));

	// Act
	advance_sources(&mut fixture).await.unwrap();

	// Assert
	let (_, response) = heard(&fixture.run);
	assert_eq!(response["done"], true);
	assert_eq!(fixture.run.phase(), RunPhase::Thinking);
}
