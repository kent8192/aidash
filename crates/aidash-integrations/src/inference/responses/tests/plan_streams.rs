//! Framing and terminal outcomes of a Responses event stream, and how a ChatGPT plan call ends
//! when its provider, access or configuration fails.
use super::*;

fn run(route: ResponsesRoute, limit: usize, stream: &str) -> Result<ModelResponse> {
	let recorder = Recorder::default();
	let mut assembler = Assembler::new(&recorder, limit, route);
	assembler.push(stream.as_bytes())?;
	assembler.finish()
}

/// A stream that breaks the protocol or its size limits is a provider failure on either route.
#[rstest::rstest]
#[case::invalid_json("data: {oops\n\n".to_owned(), "invalid response JSON")]
#[case::one_event_over_the_limit(
	format!("data: {0}\ndata: {0}\n\n", "x".repeat(40)),
	"response exceeds 64 bytes"
)]
#[case::the_stream_over_its_envelope(
	": keepalive\n".repeat(64 * 128 / 12 + 1),
	"response stream exceeds 8192 bytes"
)]
fn a_malformed_or_oversized_stream_is_refused(
	#[case] stream: String,
	#[case] expected: &str,
	#[values(ResponsesRoute::Plan, ResponsesRoute::OpenRouter)] route: ResponsesRoute,
) {
	let error = run(route, 64, &stream).unwrap_err();
	assert!(matches!(error, Error::Upstream(_)), "{error:?}");
	assert!(error.to_string().contains(expected), "{error}");
}

/// Fields without a value, `[DONE]` and an event spread over several `data` lines are all valid.
#[test]
fn multi_line_events_and_foreign_fields_do_not_disturb_the_answer() {
	let event = completed_event(json!([
		{"type":"message","content":[{"type":"output_text","text":"complete"}]}
	]));
	let lines: String = serde_json::to_string_pretty(&event)
		.unwrap()
		.lines()
		.map(|line| format!("data: {line}\n"))
		.collect();
	assert!(lines.lines().count() > 1);
	let (result, progress) = assemble(&format!("retry\ndata: [DONE]\n\n{lines}\n"));
	assert_eq!(result.unwrap().text, "complete");
	assert!(progress.is_empty());
}

/// A call announced twice stays one call, and arguments of a call never announced show nothing.
#[test]
fn progress_names_only_announced_calls() {
	let added = json!({"type":"response.output_item.added","output_index":0,
		"item":{"type":"function_call","call_id":"call-1","name":"search"}});
	let arguments = |index: u64| json!({"type":"response.function_call_arguments.delta","output_index":index,"delta":"{}"});
	let (result, progress) = assemble(&sse(&[
		added.clone(),
		added,
		arguments(5),
		arguments(0),
		completed_event(json!([
			{"type":"function_call","call_id":"call-1","name":"search","arguments":"{}"}
		])),
	]));
	assert_eq!(result.unwrap().tool_calls.len(), 1);
	let call = |argument_bytes| InferenceProgress::ToolCall {
		index: 0,
		id: Some("call-1".into()),
		name: Some("search".into()),
		argument_bytes,
	};
	assert_eq!(progress, [call(0), call(0), call(2)]);
}

/// The second announcement of a call is not charged for the call's structure again.
#[test]
fn a_repeated_announcement_costs_only_its_identity() {
	let added = json!({"type":"response.output_item.added","output_index":0,
		"item":{"type":"function_call","call_id":"c","name":"n"}});
	let recorder = Recorder::default();
	// One structure, and an identity of two bytes for every announcement.
	let limit = 256;
	let repeats = (limit - crate::inference::stream::TOOL_CALL_STRUCTURE_BYTES) / 2;
	let mut assembler = Assembler::new(&recorder, limit, ResponsesRoute::Plan);
	let event = sse(&[added]);
	for _ in 0..repeats {
		assembler.push(event.as_bytes()).unwrap();
	}
	let error = assembler.push(event.as_bytes()).unwrap_err();
	assert!(
		error.to_string().contains("response exceeds 256 bytes"),
		"{error}"
	);
}

#[test]
fn an_unknown_content_part_is_left_out_of_the_answer() {
	let response = completed(
		&json!({"status":"completed","output":[{"type":"message","content":[
			{"type":"hologram","text":"canary"},
			{"type":"output_text","text":"complete"}
		]}]}),
	)
	.unwrap();
	assert_eq!(response.text, "complete");
}

#[rstest::rstest]
#[case::no_output(json!({"status":"completed"}), "provider returned no output")]
#[case::a_subagents_call(
	json!({"status":"completed","output":[
		{"type":"function_call","call_id":"call-1","name":"search","arguments":"{}","subagent_id":"other"}
	]}),
	"Subagent function inheritance is not supported"
)]
fn an_unusable_output_is_a_provider_failure(#[case] response: Value, #[case] expected: &str) {
	let error = completed(&response).unwrap_err();
	assert!(matches!(error, Error::Upstream(_)), "{error:?}");
	assert_eq!(error.to_string(), expected);
}

#[test]
fn an_incomplete_response_without_a_known_reason_is_a_provider_failure() {
	let (result, _) = assemble(&sse(&[
		json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"novel"}}}),
	]));
	let error = result.unwrap_err();
	assert!(matches!(error, Error::Upstream(_)), "{error:?}");
	assert_eq!(
		error.to_string(),
		"provider returned an incomplete response"
	);
}

/// A size refusal inside the stream asks for less input, whatever status the plan would map it to.
#[test]
fn a_size_refusal_inside_a_plan_stream_stays_a_size_refusal() {
	let (result, _) = assemble(&sse(&[
		json!({"type":"error","code":"server_error","message":"Image too large"}),
	]));
	assert!(
		matches!(&result, Err(Error::ProviderInputTooLarge { reason, .. }) if reason == "Image too large"),
		"{result:?}"
	);
}

async fn infer(plan: &ResponsesProvider) -> Result<ModelResponse> {
	let recorder = Recorder::default();
	OutsideTx::test_root(async |outside| plan.infer(outside, request(), &recorder).await).await
}

#[rstest::rstest]
#[case::not_a_stream(
	"application/json",
	"{}",
	"ChatGPT plan usage answered without an event stream"
)]
#[case::closed_early(
	"text/event-stream",
	"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\"}\n\n",
	"provider stream ended before completion"
)]
#[tokio::test]
async fn an_unfinished_plan_answer_is_a_provider_failure(
	#[case] content_type: &'static str,
	#[case] body: &'static str,
	#[case] expected: &str,
) {
	let app = Router::new().route(
		"/responses",
		post(move || async move { ([(header::CONTENT_TYPE, content_type)], body) }),
	);
	let (url, _server) = serve(app).await;
	let (plan, access) = provider(&url, false);
	let error = infer(&plan).await.unwrap_err();
	assert!(matches!(error, Error::Upstream(_)), "{error:?}");
	assert_eq!(error.to_string(), expected);
	// Nothing about the Plan Connection is wrong.
	assert!(access.reports.lock().unwrap().is_empty());
}

/// A plan found ineligible after the stream opened is reported, so that the connection is marked
/// and its owner told.
#[tokio::test]
async fn a_streamed_ineligible_plan_is_reported() {
	let app = Router::new().route(
		"/responses",
		post(|| async {
			stream_response(&[json!({"type":"response.failed","response":{"status":"failed","error":{"code":"subscription_sharing_user_not_eligible","message":"canary"}}})])
		}),
	);
	let (url, _server) = serve(app).await;
	let (plan, access) = provider(&url, true);
	let error = infer(&plan).await.unwrap_err();
	assert!(
		matches!(error, Error::Plan(Failure::Ineligible)),
		"{error:?}"
	);
	assert_eq!(
		access.reports.lock().unwrap().as_slice(),
		[Disposition::MarkIneligible]
	);
}

/// Access that never answers, as a Secret Store that hangs.
struct SilentAccess;
#[async_trait]
impl ProviderAccess for SilentAccess {
	async fn resolve(&self, _: &mut OutsideTx, _: &Context, _: &str, _: &Source) -> Result<Access> {
		std::future::pending().await
	}
	async fn check(&self, _: &mut OutsideTx, _: &Context, _: &str, _: &Source) -> Result<()> {
		unreachable!("inference never preflights a credential")
	}
}

#[tokio::test(start_paused = true)]
async fn the_request_deadline_ends_a_plan_call_that_never_gets_its_token() {
	let (mut plan, _) = provider("http://127.0.0.1:9", false);
	plan.access = Arc::new(SilentAccess);
	plan.config.request_timeout_secs = Some(5);
	let error = infer(&plan).await.unwrap_err();
	// No request was sent, so the call can be repeated without paying twice.
	assert!(error.provider_dispatch_blocked(), "{error:?}");
	assert_eq!(error.to_string(), "model inference timed out");
}

/// The plan transport is never wired for a model that a Plan Connection does not serve.
#[test]
fn a_model_without_a_plan_connection_gets_no_plan_transport() {
	let (mut plan, access) = provider("http://127.0.0.1:9", false);
	plan.config.plan_connection = None;
	assert!(matches!(
		crate::inference::plan_provider(
			plan.clients.clone(),
			plan.config.clone(),
			access,
			personal_scope(plan.context.tenant_id),
			plan.context.clone(),
			None,
			None
		),
		Err(Error::Plan(Failure::Misconfigured))
	));
}
