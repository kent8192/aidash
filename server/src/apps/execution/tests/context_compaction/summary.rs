//! The Summary Stage on the Agent's own model, and repeated Journal reads (ADR 0125).
use super::*;

/// Compaction attempts of one Run: stage, outcome and the summarized range.
async fn attempts(l: &LongRun, run: Uuid) -> Vec<(String, Option<String>, i64, i64)> {
	sqlx::query_as(
		"SELECT stage, outcome, source_from_seq, source_through_seq FROM context_compaction_attempts \
		 WHERE run_id = $1 ORDER BY created_at, id",
	)
	.bind(run)
	.fetch_all(l.f.store.pool.fixture_driver())
	.await
	.unwrap()
}

/// Queue `turns` tool-call turns whose assistant text is too large to offload.
fn talkative(l: &LongRun, turns: usize) {
	for n in 0..turns {
		let text = format!("reasoning{n} ").repeat(650);
		l.reply(json!({"role":"assistant","content":text,"tool_calls":[{"id":format!("call-{n}"),"type":"function","function":{"name":"plugin_0","arguments":json!({"n":n}).to_string()}}]}), if n == 8 { 48_000 } else { 1_000 });
		l.tool_result(json!({"n":n}));
	}
}

#[rstest::rstest]
#[tokio::test]
async fn history_offloading_cannot_fit_is_summarized_on_the_agents_own_model(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// Arrange: assistant text dominates the history, so markers cannot help.
	// A history rewrite invalidates the provider anchor. The retained
	// assistant text must also exceed the soft fallback threshold.
	let l = LongRun::new(runtime, json!({"compaction_threshold":12_000})).await;
	let run = l.delegate().await;
	talkative(&l, 10);
	l.reply(json!({"role":"assistant","content":"Finished"}), 1);

	// Act
	let done = l.complete(run.id).await;

	// Assert: one Summary Stage request went to the Agent's own model.
	let summaries = l.summary_calls();
	assert!(!summaries.is_empty(), "no Summary Stage request was sent");
	for body in &summaries {
		assert_eq!(body["model"], "fixture-small", "{body}");
	}
	let attempts = attempts(&l, run.id).await;
	let adopted: Vec<_> = attempts
		.iter()
		.filter(|(stage, outcome, _, _)| {
			stage == "summary" && outcome.as_deref() == Some("adopted")
		})
		.collect();
	assert!(!adopted.is_empty(), "{attempts:?}");
	let (_, _, from, through) = adopted[0];
	assert!(from <= through);
	// Its Usage Record is a Summary Model Call on the same model, never a
	// calibration sample of the main request.
	let usage = l.usage(run.id).await;
	let summary_usage: Vec<&Usage> = usage.iter().filter(|u| u.purpose == "summary").collect();
	assert_eq!(summary_usage.len(), summaries.len(), "{usage:?}");
	assert!(
		summary_usage.iter().all(|u| u.model_id == "small"
			&& u.outcome == "completed"
			&& u.calibration_sample.is_none()),
		"{summary_usage:?}"
	);
	// Later requests carry the Execution Summary instead of the folded turns,
	// while the Journal keeps every original turn.
	let inferences = l.inferences();
	let last = inferences.last().unwrap().to_string();
	assert!(
		last.contains("Continue the task."),
		"the summary prose is not in the request"
	);
	// The folded assistant turns leave the history. Step state outside the
	// history may still quote the Thread, so only history messages count.
	let carries_first_turn = |body: &Value| {
		body["messages"].as_array().unwrap().iter().any(|message| {
			message["role"] == "assistant" && message.to_string().contains("reasoning0 reasoning0")
		})
	};
	assert!(
		inferences.iter().any(carries_first_turn),
		"first turn missing before compaction"
	);
	assert!(
		!carries_first_turn(inferences.last().unwrap()),
		"folded history reached the provider"
	);
	let journal = l.journal(run.id).await;
	assert!(
		journal
			.iter()
			.any(|(_, event)| event.to_string().contains("reasoning0 reasoning0"))
	);
	assert!(done.context.execution_summary.is_some());
	assert!(
		l.events(run.id)
			.await
			.contains(&"context.compacted".to_owned())
	);
	l.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_invalid_automatic_summary_falls_through_to_inference(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// Arrange: the history needs a summary, and every summary answer is not JSON.
	// A history rewrite invalidates the provider anchor. The retained
	// assistant text must also exceed the soft fallback threshold.
	let l = LongRun::new(runtime, json!({"compaction_threshold":12_000})).await;
	let run = l.delegate().await;
	talkative(&l, 10);
	for _ in 0..8 {
		l.summaries
			.lock()
			.unwrap()
			.push_back(json!("not a summary"));
	}

	// Act
	l.reply(json!({"role":"assistant","content":"Finished"}), 1);
	let done = l.complete(run.id).await;

	// Assert: the projection stays unsummarized and the attempt is recorded as invalid.
	assert!(done.context.execution_summary.is_none());
	let attempts = attempts(&l, run.id).await;
	assert!(
		attempts
			.iter()
			.any(|(_, outcome, _, _)| outcome.as_deref() == Some("invalid")),
		"{attempts:?}"
	);
	assert!(
		!l.events(run.id)
			.await
			.contains(&"context.compacted".to_owned())
	);
	l.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn reading_one_journal_range_repeatedly_requests_a_summary_while_the_request_fits(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// Arrange: one result is offloaded on arrival. Its sentinel lies past the
	// marker's 300-character head, so only a Journal read can return it.
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	l.call("call-big", "plugin_0", json!({}), None);
	l.tool_result(
		json!({"body":format!("{}JOURNAL-SENTINEL{}", "a".repeat(400), "b".repeat(18_000))}),
	);
	// The Agent reads the offloaded entry three times. Its seq is learned below.
	let first = l
		.step_until(run.id, 16, |run| {
			tool_results(run)
				.iter()
				.any(|(_, result)| result["contract"] == "aidash.context.offloaded-result/1")
		})
		.await;
	let (_, marker) = tool_results(&first)
		.into_iter()
		.find(|(id, _)| id == "call-big")
		.unwrap();
	let seq = marker["journal"]["from_seq"].as_u64().unwrap();
	for n in 0..3 {
		l.call(
			&format!("read-{n}"),
			"journal_read",
			json!({"from_seq":seq,"through_seq":seq,"max_chars":1500}),
			None,
		);
	}
	l.reply(json!({"role":"assistant","content":"Finished"}), 1);

	// Act
	let done = l.complete(run.id).await;

	// Assert: each read returned the original from the Journal, not the marker.
	let inferences = l.inferences();
	for n in 0..3 {
		let id = format!("read-{n}");
		assert!(
			inferences
				.iter()
				.flat_map(wire_tool_results)
				.any(|(call, content)| { call == id && content.contains("JOURNAL-SENTINEL") }),
			"{id} did not return the original"
		);
	}
	// The third read of one range asked for the Summary Stage although the
	// request fits, and the Agent was told why.
	assert!(
		!l.summary_calls().is_empty(),
		"repeated reads did not request a summary"
	);
	assert!(
		inferences
			.iter()
			.any(|body| body.to_string().contains("read repeatedly")),
		"no request carried the repeated-read notice"
	);
	assert!(
		l.usage(run.id)
			.await
			.iter()
			.filter(|u| u.purpose == "main")
			.all(|u| u.estimated_tokens.is_none())
	);
	assert!(!done.context.offload_reads.summary_pending);
	l.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn searching_the_journal_and_reading_distinct_pages_does_not_request_a_summary(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	let needle = "ORIGINAL-JOURNAL-TEXT";
	l.call("big", "plugin_0", json!({}), None);
	l.tool_result(json!({"body": format!("{}{needle}{}", "東".repeat(500), "z".repeat(18_000))}));
	let offloaded = l
		.step_until(run.id, 16, |current| {
			tool_results(current)
				.iter()
				.any(|(id, result)| id == "big" && result["journal"]["from_seq"].is_u64())
		})
		.await;
	let results = tool_results(&offloaded);
	let marker = &results.iter().find(|(id, _)| id == "big").unwrap().1;
	let seq = marker["journal"]["from_seq"].as_u64().unwrap();
	assert!(!marker.to_string().contains(needle));

	l.call(
		"search",
		"journal_search",
		json!({"query":needle.to_lowercase(),"from_seq":seq,"through_seq":seq}),
		None,
	);
	for offset in [0, 200, 400] {
		l.call(
			&format!("page-{offset}"),
			"journal_read",
			json!({"from_seq":seq,"through_seq":seq,"offset":offset,"max_chars":200}),
			None,
		);
	}
	l.reply(json!({"role":"assistant","content":"Finished"}), 1);
	let done = l.complete(run.id).await;

	let results = tool_results(&done);
	let search = &results.iter().find(|(id, _)| id == "search").unwrap().1;
	let hits = search["results"].as_array().unwrap();
	assert_eq!(hits.len(), 1);
	assert_eq!(hits[0]["seq"], seq);
	assert!(hits[0]["snippet"].as_str().unwrap().contains(needle));
	for offset in [0, 200, 400] {
		let id = format!("page-{offset}");
		let page = &results.iter().find(|(call, _)| call == &id).unwrap().1;
		assert_eq!(page["offset"], offset);
		assert_eq!(page["next_offset"], offset + 200);
		assert_eq!(page["text"].as_str().unwrap().chars().count(), 200);
	}
	assert!(l.summary_calls().is_empty());
	assert!(!done.context.offload_reads.summary_pending);
	l.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn manual_recompaction_resumes_the_same_run_after_eight_failed_dispatches(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	let control = format!("/api/executions/{}/control", run.id);
	talkative(&l, 8);
	// A real rejection starts recovery. Each manual Resume may re-run
	// the Summary but cannot resend the rejected main projection.
	l.reject(400, overflow_body());
	// A second rejection after the eligible old step states are offloaded
	// requires a Summary to reduce the protected assistant text.
	l.reject(400, overflow_body());
	l.reply(json!({"role":"assistant","content":"Finished"}), 1);
	for _ in 0..8 {
		l.summaries
			.lock()
			.unwrap()
			.push_back(json!("invalid summary"));
	}
	for count in 1..=8 {
		l.context_paused(run.id, Failure::SummaryInvalid).await;
		assert_eq!(l.summary_calls().len(), count);
		let (status, body) =
			common::post(&l.app, &l.token, &control, json!({"action":"resume"})).await;
		assert_eq!(status, 200, "{body}");
	}
	let paused = l
		.context_paused(run.id, Failure::SummaryAllowanceExhausted)
		.await;
	let details = paused.recovery.summary_exhaustion.unwrap();
	assert_eq!(details.used, 8);
	assert_eq!(details.limit, 8);
	assert!(details.needed_tokens > 0);
	assert_eq!(l.summary_calls().len(), 8);
	assert_eq!(attempts(&l, run.id).await.len(), 8);
	let journal = l.journal(run.id).await;
	let request = json!({"action":"resume", "manual_recompaction":details.pause_id});
	let (first, duplicate) = tokio::join!(
		common::post(&l.app, &l.token, &control, request.clone()),
		common::post(&l.app, &l.token, &control, request),
	);
	assert!(
		matches!((first.0, duplicate.0), (200, 409) | (409, 200)),
		"{first:?} {duplicate:?}"
	);
	let resumed = l.run(run.id).await;
	assert_eq!(resumed.control, RunControl::Active);
	assert_eq!(resumed.recovery.manual_summary, Some(details));
	assert_eq!(
		resumed.context.binding_snapshot,
		paused.context.binding_snapshot
	);
	let done = l.complete(run.id).await;
	assert!(done.recovery.manual_summary.is_none());
	assert!(done.context.execution_summary.is_some());
	assert!(l.journal(run.id).await.starts_with(&journal));
	let events = l.events(run.id).await;
	assert_eq!(
		events
			.iter()
			.filter(|e| *e == "execution.manual_recompaction")
			.count(),
		1
	);
	let summaries = l.summary_calls().len();
	assert!(summaries >= 9);
	assert_eq!(
		summaries,
		l.usage(run.id)
			.await
			.iter()
			.filter(|row| row.purpose == "summary")
			.count()
	);
	l.close().await;
}
