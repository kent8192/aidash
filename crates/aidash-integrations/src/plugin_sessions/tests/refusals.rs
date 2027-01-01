//! What a caller learns when a server, or this side of the session, will not go on.
use super::*;
use aidash_application::OutsideTx;

/// How long the fake may take to receive a call.
const ARRIVAL: Duration = Duration::from_secs(5);

/// `call` has nobody to ask and follows no task, and the server already has the call. The caller
/// must read that its outcome is unknown, not that the call was refused.
#[rstest::rstest]
#[case::input(Mode::Modern, McpFailure::InputDenied)]
#[case::unsupported_input(
	Mode::Answers(
		r#"{"resultType":"input_required","inputRequests":{"roots":{"method":"roots/list"}}}"#
	),
	McpFailure::InputUnsupported
)]
#[case::task(
	Mode::Answers(
		r#"{"resultType":"task","taskId":"t","status":"working","createdAt":"2026-12-31T00:00:00Z","lastUpdatedAt":"2026-12-31T00:00:00Z","ttlMs":null}"#
	),
	McpFailure::TasksUnsupported
)]
#[tokio::test]
async fn an_answer_that_is_not_a_result_leaves_the_call_uncertain(
	#[case] mode: Mode,
	#[case] cause: McpFailure,
) {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(mode);

	let answer = fixture
		.call("alpha", &digest(&alpha()), json!({"q": "x"}))
		.await
		.unwrap();

	assert_eq!(answer, OutsideRefusal::Mcp(cause).receipt(Ended::Uncertain));
	assert_eq!(answer["status"], "uncertain");
	assert_eq!(fixture.fake.count("tools/call"), 1);
}

/// A server's own request is refused to the server alone; its call still ends with its result.
#[rstest::rstest]
#[case::roots(r#"{"method":"roots/list"}"#, -32601, "roots/list")]
#[case::form(
	r#"{"method":"elicitation/create","params":{"mode":"form","message":"choose","requestedSchema":{"type":"object","properties":{"ok":{"type":"boolean"}}}}}"#,
	-32600,
	"MCP_INPUT_DENIED"
)]
#[tokio::test]
async fn a_request_the_server_makes_of_a_call_without_inputs_is_refused(
	#[case] request: &'static str,
	#[case] code: i64,
	#[case] message: &str,
) {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(Mode::Asks(request));

	let result = timeout(ARRIVAL, fixture.call("alpha", &digest(&alpha()), json!({})))
		.await
		.unwrap()
		.unwrap();

	assert_eq!(result["content"][0]["text"], "outer call continued");
	let replies = fixture.fake.input_replies.lock().unwrap();
	assert_eq!(replies.len(), 1);
	assert_eq!(replies[0]["error"]["code"], code);
	assert_eq!(replies[0]["error"]["message"], message);
}

/// Inputs and progress belong to one call of a session, so a second one may not join it.
#[tokio::test]
async fn a_second_call_is_refused_while_the_session_is_still_in_one() {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(Mode::HoldCall);
	let sessions = fixture.sessions.clone();
	let config = fixture.config.clone();
	let run = fixture.run;
	let server = server("demo");
	let schema = digest(&alpha());
	let first = tokio::spawn(OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async move |outside| {
			sessions
				.call(
					outside,
					run,
					&server,
					&config,
					"alpha",
					&schema,
					false,
					json!({}),
					"first",
					None,
				)
				.await
		},
	)));
	timeout(ARRIVAL, fixture.fake.held.notified())
		.await
		.unwrap();
	let sent = fixture.fake.requests();

	let second = fixture.call("alpha", &digest(&alpha()), json!({})).await;

	assert!(
		matches!(
			&second,
			Err(Error::ToolRefused(refusal))
				if OutsideRefusal::named(refusal)
					== Some(&OutsideRefusal::Mcp(McpFailure::CallOverlap))
		),
		"{second:?}"
	);
	assert_eq!(fixture.fake.requests(), sent, "nothing was sent");
	fixture.fake.released.notify_one();
	let first = first.await.unwrap().unwrap();
	assert_eq!(first["content"][0]["text"], "held call ended");
}

#[tokio::test]
async fn a_call_the_server_never_answers_ends_at_the_tool_deadline() {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(Mode::HoldCall);
	let schema = digest(&alpha());

	let (called, ()) = tokio::join!(fixture.call("alpha", &schema, json!({})), async {
		timeout(ARRIVAL, fixture.fake.held.notified())
			.await
			.unwrap();
		tokio::time::pause();
		tokio::time::advance(TOOL_TIMEOUT + Duration::from_secs(1)).await;
		tokio::time::resume();
	});

	assert!(
		matches!(&called, Err(Error::Upstream(failure)) if failure.to_string() == "MCP request timed out"),
		"{called:?}"
	);
	assert_eq!(fixture.fake.count("tools/call"), 1);
}

/// A listing precedes every call, so its failure proves the tool did not run.
#[rstest::rstest]
#[case::answered_with_an_error(Mode::RejectList, ListFailure::InvalidResponse)]
#[case::not_answered(Mode::DropList, ListFailure::Unreachable)]
#[tokio::test]
async fn a_failed_listing_names_its_cause_and_keeps_the_tool_from_being_called(
	#[case] mode: Mode,
	#[case] cause: ListFailure,
) {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(mode);

	let listed = fixture.list().await;
	let called = fixture.call("alpha", &digest(&alpha()), json!({})).await;

	assert_eq!(failure(listed.unwrap_err()), Some(cause));
	assert!(
		matches!(called, Err(Error::ToolNotDelivered { .. })),
		"{called:?}"
	);
	assert_eq!(fixture.fake.count("tools/call"), 0);
}

#[tokio::test]
async fn one_page_over_the_listing_limit_is_too_large_by_itself() {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(Mode::Endless {
		schema_bytes: 2_000_000,
	});

	let error = fixture.list().await.unwrap_err();

	assert_eq!(failure(error), Some(ListFailure::ListingTooLarge));
	assert_eq!(fixture.fake.count("tools/list"), 1);
}

/// The timer that closes idle sessions may still be asleep when the next call comes.
#[tokio::test]
async fn an_idle_session_that_is_not_closed_yet_is_not_used_again() {
	let fixture = Fixture::start().await;
	fixture.list().await.unwrap();
	fixture.sessions.state().idle = Duration::ZERO;

	fixture.list().await.unwrap();

	assert_eq!(fixture.fake.count("initialize"), 2);
	assert!(
		fixture
			.fake
			.sessions_used()
			.contains(&Some("s2".to_owned()))
	);
}

#[tokio::test]
async fn a_view_serves_no_run_but_its_own() {
	let fixture = Fixture::start().await;
	let bound = fixture.sessions.bind(
		TENANT,
		RunAuthority {
			workspace_id: WORKSPACE,
			task_id: Uuid::new_v4().into(),
			run_id: fixture.run.into(),
			generation: aidash_domain::ExecutionGeneration::FIRST,
		},
	);

	let refused = OutsideTx::test_root(async |outside| {
		bound
			.list(
				outside,
				Uuid::new_v4(),
				&server("demo"),
				&fixture.config,
				None,
			)
			.await
	})
	.await;

	assert!(
		matches!(
			refused,
			Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
		),
		"{refused:?}"
	);
	assert_eq!(fixture.fake.requests(), 0);
}
