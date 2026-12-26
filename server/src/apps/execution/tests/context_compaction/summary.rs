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

/// An open shared Provider Outage during the Summary Stage must park the Run
/// in Outage Wait locally without recording `inference_usage`,
/// `inference_attempts`, `inference.*` events, or `provider_dispatched = true`,
/// and without consuming the 8-call Summary Allowance across repeated wakes.
/// Once the outage recovers, the Summary Stage proceeds and completes (#1707).
#[rstest::rstest]
#[tokio::test]
async fn open_provider_outage_does_not_record_dispatch_or_consume_summary_allowance(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	use aidash_server::domain::{RunState, WaitingState};

	let l = LongRun::new(runtime, json!({"compaction_threshold":10_000})).await;
	let run_b = l.delegate().await;
	// Queue 2 large assistant turns (~22 KB, or 5,500 estimated tokens, each):
	// the first stays under the threshold. The second reports the 6,000 tokens
	// it was sent, so the next `Thinking` step is over it and enters the Summary
	// Stage to fold turn 1.
	for (n, prompt_tokens) in [(0, 1), (1, 6_000)] {
		let text = format!("reasoning{n} ").repeat(2000);
		l.reply(
			json!({"role":"assistant","content":text,"tool_calls":[{"id":format!("call-{n}"),
				"type":"function","function":{"name":"plugin_0","arguments":json!({"n":n}).to_string()}}]}),
			prompt_tokens,
		);
		l.tool_result(json!({"n":n}));
	}
	let _ = Box::pin(l.step_until(run_b.id, 12, |run| {
		matches!(run.state, RunState::Thinking(_))
			&& run
				.context
				.history
				.iter()
				.filter(|entry| matches!(entry.event, ContextEvent::Tool { .. }))
				.count() == 2
	}))
	.await;
	assert!(l.summary_calls().is_empty());
	let usage_before = l.usage(run_b.id).await.len();
	let attempts_before: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM inference_attempts WHERE run_id = $1")
			.bind(run_b.id)
			.fetch_one(l.f.store.pool.fixture_driver())
			.await
			.unwrap();
	let inf_events_before = l
		.events(run_b.id)
		.await
		.into_iter()
		.filter(|kind| matches!(kind.as_str(), "inference.started" | "inference.interrupted"))
		.count();

	let (status, paused) = common::post(
		&l.app,
		&l.token,
		&format!("/api/executions/{}/control", run_b.id),
		json!({"action":"pause"}),
	)
	.await;
	assert_eq!(status, 200, "{paused}");

	// Open a shared Provider Outage on the same `small` model via a second Run A.
	l.replies.lock().unwrap().push_back(Reply::Limited);
	let task_a = common::start_agent_version_on_node(
		&l.app,
		&l.token,
		"acme",
		"Summary outage opener",
		"Reply",
		None,
		("research", AGENT_VERSION),
	)
	.await;
	let run_a_id = aidash_server::database::test_root(async |outside| {
		l.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.task_id == task_a)
	.unwrap()
	.id;
	let worker = Harness {
		federation: l.f.clone(),
	};
	for _ in 0..5 {
		let a = l.run(run_a_id).await;
		if matches!(&a.state, RunState::Waiting(_)) {
			break;
		}
		Box::pin(worker.worker_once()).await.unwrap();
	}
	let mut run_a = l.run(run_a_id).await;
	assert!(
		matches!(&run_a.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { service, .. } if service == "Provider")),
		"{run_a:?}"
	);

	let (status, resumed) = common::post(
		&l.app,
		&l.token,
		&format!("/api/executions/{}/control", run_b.id),
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(status, 200, "{resumed}");

	// Step Run B into Summary Stage 9 times (more than the 8-call default
	// Summary Allowance) while the shared outage is open.
	for wake in 0..9 {
		if wake > 0 {
			let mut b = l.run(run_b.id).await;
			common::wake_outage_member(&l.f.store, &mut b).await;
		}
		for _ in 0..3 {
			Box::pin(worker.worker_once()).await.unwrap();
			if matches!(&l.run(run_b.id).await.state, RunState::Waiting(_)) {
				break;
			}
		}
		let current = l.run(run_b.id).await;
		assert!(
			matches!(&current.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { service, .. } if service == "Provider")),
			"wake {wake}: expected Outage Wait, got {current:?}"
		);
	}

	assert!(
		l.summary_calls().is_empty(),
		"blocked Summary Stage must not send provider requests"
	);
	assert_eq!(
		l.usage(run_b.id).await.len(),
		usage_before,
		"blocked Summary Stage must record 0 new inference_usage rows"
	);
	let attempt_count: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM inference_attempts WHERE run_id = $1")
			.bind(run_b.id)
			.fetch_one(l.f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(attempt_count, attempts_before);
	let inf_events_after = l
		.events(run_b.id)
		.await
		.into_iter()
		.filter(|kind| matches!(kind.as_str(), "inference.started" | "inference.interrupted"))
		.count();
	assert_eq!(inf_events_after, inf_events_before);

	let summary_attempts: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM context_compaction_attempts WHERE run_id = $1 AND stage = 'summary'",
	)
	.bind(run_b.id)
	.fetch_one(l.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		summary_attempts, 0,
		"blocked Summary Stage must not consume Summary Allowance"
	);

	let dispatched_summary: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM context_compaction_attempts WHERE run_id = $1 AND provider_dispatched = true",
	)
	.bind(run_b.id)
	.fetch_one(l.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		dispatched_summary, 0,
		"provider_dispatched must not be set true during an open outage"
	);

	// Recover the outage and ensure Run B still has its Summary Allowance intact
	// and completes both Summary Stage and the Run.
	common::advance_provider_retry(&l.f.store, &mut run_a, false).await;
	for _ in 0..30 {
		let a = l.run(run_a_id).await;
		let mut b = l.run(run_b.id).await;
		if a.phase() == RunPhase::Completed && b.phase() == RunPhase::Completed {
			break;
		}
		if matches!(&b.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { .. }))
		{
			common::wake_outage_member(&l.f.store, &mut b).await;
		}
		Box::pin(worker.worker_once()).await.unwrap();
	}
	let done_b = l.run(run_b.id).await;
	assert_eq!(done_b.phase(), RunPhase::Completed, "{done_b:?}");
	assert!(done_b.context.execution_summary.is_some());
	assert!(
		l.events(run_b.id)
			.await
			.contains(&"context.compacted".to_owned())
	);
	let summary_usage: Vec<_> = l
		.usage(run_b.id)
		.await
		.into_iter()
		.filter(|u| u.purpose == "summary" && u.outcome == "completed")
		.collect();
	assert_eq!(summary_usage.len(), 1, "{summary_usage:?}");
	let dispatched_after: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM context_compaction_attempts WHERE run_id = $1 AND outcome = 'adopted' AND provider_dispatched = true",
	)
	.bind(run_b.id)
	.fetch_one(l.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(dispatched_after, 1);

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

/// A provider that refuses the Summary Stage ends the Run without any answer.
/// The person who owns the Task continues it from its settlement (#1621).
#[rstest::rstest]
#[tokio::test]
async fn a_refused_summary_fails_the_root_and_its_owner_resumes_it_without_a_completion_message(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// Arrange: two rejections make the Run need a Summary, and the provider
	// refuses that request for another reason than its size.
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	talkative(&l, 8);
	l.reject(400, overflow_body());
	l.reject(400, overflow_body());
	l.reply(json!({"role":"assistant","content":"Finished"}), 1);
	l.summary_refusals.lock().unwrap().push_back((
		422,
		json!({"error":{"code":422,"message":"response_format is not supported"}}),
	));

	// Act: the real worker ends the Run.
	let failed = l
		.step_until(run.id, 64, |run| run.phase() == RunPhase::Failed)
		.await;

	// Assert: the settlement names the provider, and nobody wrote an answer.
	assert_eq!(l.summary_calls().len(), 1);
	assert!(failed.context.execution_summary.is_none());
	let first = settlements(&l).await;
	assert_eq!(first.len(), 1, "{first:?}");
	assert_eq!(
		first[0].failure_public_code.as_deref(),
		Some("provider.model_unavailable")
	);
	assert_eq!(first[0].completion_message_id, None);
	assert!(completions(&l, run.thread_id).await.is_empty());
	let goal = format!("/api/tasks/{}/goal", l.task);
	let (status, detail) = common::request(&l.app, &l.token, "GET", &goal, Value::Null).await;
	assert_eq!(status, 200, "{detail}");
	assert_eq!(detail["stopped"]["retry_class"], "same_goal_eligible");
	assert_eq!(detail["stopped"]["unrecorded_calls"], json!([]));

	// Act: the owner keeps the Goal and continues, and repeats the request.
	let task = aidash_server::database::test_root(async |outside| {
		l.f.store.task(outside, &TEST_FIXTURE, l.task).await
	})
	.await
	.unwrap();
	let change = json!({"goal":task.goal,"expected_revision":task.revision,"resume":true,
		"operation_id":Uuid::new_v4()});
	for _ in 0..2 {
		let (status, body) =
			common::request(&l.app, &l.token, "PATCH", &goal, change.clone()).await;
		assert_eq!(status, 200, "{body}");
	}
	let resumed = l.run(run.id).await;
	assert_eq!(resumed.phase(), RunPhase::Thinking);
	assert_eq!(
		resumed.context.completion_attempt,
		failed.context.completion_attempt + 1
	);
	let done = l.complete(run.id).await;

	// Assert: the same Run made the Summary and gave the only answer, and the
	// failed attempt keeps its own settlement.
	assert!(done.context.execution_summary.is_some());
	assert_eq!(completions(&l, run.thread_id).await, ["Finished"]);
	let both = settlements(&l).await;
	assert_eq!(both.len(), 2, "{both:?}");
	assert_eq!(both[0], first[0]);
	assert_ne!(both[1].attempt_id, first[0].attempt_id);
	assert_eq!(both[1].failure_public_code, None);
	l.close().await;
}

/// What the tests read of one Task Settlement.
#[derive(Debug, PartialEq, sqlx::FromRow)]
struct Settled {
	attempt_id: Option<Uuid>,
	failure_public_code: Option<String>,
	completion_message_id: Option<Uuid>,
}

/// The settlements of the fixture Task, in order.
async fn settlements(l: &LongRun) -> Vec<Settled> {
	sqlx::query_as(
		"SELECT attempt_id, failure_public_code, completion_message_id FROM execution_task_settlements \
		 WHERE task_id = $1 ORDER BY settled_at, created_at",
	)
	.bind(l.task)
	.fetch_all(l.f.store.pool.fixture_driver())
	.await
	.unwrap()
}

/// The text of every Completion Message in the Thread.
async fn completions(l: &LongRun, thread: Uuid) -> Vec<String> {
	aidash_server::database::test_root(async |outside| {
		l.f.store.snapshot(outside, &TEST_FIXTURE, thread).await
	})
	.await
	.unwrap()
	.messages
	.into_iter()
	.filter(|message| message.completion.is_some())
	.map(|message| message.content)
	.collect()
}
