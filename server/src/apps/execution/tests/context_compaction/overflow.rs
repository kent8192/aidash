//! Provider-reported Context Overflow and typed pauses (ADR 0010-staged).
use super::*;

#[rstest::rstest]
#[tokio::test]
async fn a_provider_overflow_retries_after_offloading_and_resets_the_episode(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// Arrange: the provider rejects the first request for its context length.
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	l.call("reducible", "plugin_0", json!({}), None);
	l.tool_result(large("evidence", 9000));
	l.reject(400, overflow_body());
	l.reply(json!({"role":"assistant","content":"Finished"}), 1);

	// Act
	let done = l.complete(run.id).await;

	assert!(done.context.recovery.is_initial());
	let attempts = l.inferences();
	assert_eq!(attempts.len(), 3);
	assert!(attempts[2].to_string().len() < attempts[1].to_string().len());
	let usage = l.usage(run.id).await;
	let main: Vec<&Usage> = usage.iter().filter(|u| u.purpose == "main").collect();
	assert_eq!(main.len(), 3, "{usage:?}");
	assert_eq!(main[1].outcome, "rejected");
	assert_eq!(main[1].rejection_class.as_deref(), Some("context_overflow"));
	assert_eq!(main[2].outcome, "completed");
	assert!(
		l.events(run.id)
			.await
			.contains(&"execution.context_overflow".to_owned())
	);
	l.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_rejected_minimum_pauses_without_resending_it(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// Arrange: the provider keeps rejecting, and a later answer would call a tool.
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	for _ in 0..4 {
		l.reject(400, overflow_body());
	}
	l.call("never", "plugin_0", json!({}), None);

	// Act
	l.context_paused(run.id, Failure::ContextUnreducible).await;

	// Assert: recovery is bounded and typed; no tool call was dispatched.
	assert_eq!(l.effects(), 0);
	let attempts = l.inferences().len();
	assert_eq!(attempts, 1, "the unchanged request cannot be retried");
	assert!(
		l.usage(run.id)
			.await
			.iter()
			.all(|u| u.rejection_class.as_deref() == Some("context_overflow"))
	);
	l.close().await;
}

#[rstest::rstest]
#[case::length("length", Failure::OutputTruncated)]
#[case::content_filter("content_filter", Failure::Refused)]
#[tokio::test]
async fn a_terminal_answer_pauses_and_never_dispatches_its_tool_call(
	#[case] finish: &str,
	#[case] reason: Failure,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// The provider includes a tool call alongside a terminal finish reason.
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	l.raw(json!({"choices":[{"index":0,"finish_reason":finish,"message":{"role":"assistant",
		"content":null,"tool_calls":[{"id":"cut","type":"function","function":{"name":"plugin_0","arguments":"{}"}}]}}],
		"usage":{"prompt_tokens":10,"completion_tokens":1024}}));

	// Act
	let paused = l.context_paused(run.id, reason).await;

	// Assert
	assert_eq!(l.inferences().len(), 1);
	assert_eq!(l.effects(), 0);
	assert!(tool_results(&paused).is_empty());
	l.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn openrouter_requests_disable_provider_transforms_so_only_the_policy_reduces_context(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// The first tool turn gives recovery a concrete result to offload.
	let l = LongRun::openrouter(runtime).await;
	let run = l.delegate().await;
	l.call("call-0", "plugin_0", json!({}), None);
	l.tool_result(large("evidence", 9000));
	l.reject(400, json!({"error":{"code":"provider_context_overflow"}}));
	l.reply(json!({"role":"assistant","content":"Finished"}), 1);

	// Act
	l.complete(run.id).await;

	// Assert: every request on the wire, including the reduced retry, turns
	// OpenRouter's middle-out compression off.
	let inferences = l.inferences();
	assert_eq!(inferences.len(), 3, "{inferences:?}");
	for body in &inferences {
		assert_eq!(body["transforms"], json!([]), "{body}");
		assert!(
			body["plugins"]
				.as_array()
				.unwrap()
				.contains(&json!({"id":"context-compression","enabled":false}))
		);
		assert!(body.get("max_tokens").is_none());
		assert_eq!(body["model"], "vendor/fixture-small");
	}
	assert_eq!(l.effects(), 1);
	l.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn mid_generation_window_exhaustion_is_billed_without_acceptance_or_recovery(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};

	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	l.raw(json!({
        "choices":[{"index":0,"finish_reason":"length","native_finish_reason":"model_context_window_exceeded",
            "message":{"role":"assistant","content":"Partial answer","tool_calls":[
                {"id":"cut","type":"function","function":{"name":"plugin_0","arguments":"{"}}
            ]}}],
        "usage":{"prompt_tokens":51000,"completion_tokens":100}
    }));

	let paused = l
		.context_paused(run.id, Failure::ModelContextWindowExceeded)
		.await;

	// The ledger accounts for the bill even though no response entered the Run.
	let query = Query::select()
		.columns([Alias::new("input_tokens"), Alias::new("output_tokens")])
		.from(Alias::new("inference_usage"))
		.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)))
		.to_string(PostgresQueryBuilder);
	let charges = sqlx::query_as::<_, (i64, i64)>(&query)
		.fetch_all(l.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(charges, [(51000, 100)]);
	assert!(paused.context.usage.is_none());
	assert!(paused.context.input_anchor.is_none());
	assert!(paused.context.recovery.is_initial());
	assert!(paused.context.accepted_page_images.is_empty());
	assert!(tool_results(&paused).is_empty());
	assert_eq!(l.model_calls().len(), 1);
	assert_eq!(l.effects(), 0);
	l.close().await;
}

#[rstest::rstest]
#[case::provider(false, "provider_input_too_large")]
#[case::broker(true, "broker_request_body_too_large")]
#[tokio::test]
async fn payload_rejection_offloads_old_results_without_calling_a_summarizer(
	#[case] broker: bool,
	#[case] class: &str,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	let l = if broker {
		LongRun::openrouter(runtime).await
	} else {
		LongRun::new(runtime, json!({})).await
	};
	let run = l.delegate().await;
	for n in 0..3 {
		l.call(&format!("read-{n}"), "plugin_0", json!({"n":n}), None);
		l.tool_result(large(&format!("evidence{n}"), 9000));
	}
	l.reject(
		413,
		if broker {
			json!({"error":{"code":"broker_request_body_too_large"}})
		} else {
			json!({})
		},
	);
	l.reply(json!({"role":"assistant","content":"Finished"}), 123);
	let done = l.complete(run.id).await;
	let requests = l.inferences();
	assert_eq!(requests.len(), 5);
	assert!(requests[4].to_string().len() < requests[3].to_string().len());
	assert_eq!(
		l.usage(run.id).await[3].rejection_class.as_deref(),
		Some(class)
	);
	assert!(l.summary_calls().is_empty());
	assert!(done.context.recovery.is_initial());
	l.close().await;
}
