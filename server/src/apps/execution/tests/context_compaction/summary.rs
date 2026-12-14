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
		l.call(
			&format!("call-{n}"),
			"plugin_0",
			json!({"n":n}),
			Some(&text),
		);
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
	let l = LongRun::new(runtime, json!({})).await;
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
		summary_usage
			.iter()
			.all(|u| u.model_id == "small" && u.outcome == "completed" && !u.calibration_sample),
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
async fn an_invalid_summary_that_was_needed_pauses_the_run_with_its_reason(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// Arrange: the history needs a summary, and every summary answer is not JSON.
	let l = LongRun::new(runtime, json!({})).await;
	let run = l.delegate().await;
	talkative(&l, 10);
	for _ in 0..8 {
		l.summaries
			.lock()
			.unwrap()
			.push_back(json!("not a summary"));
	}

	// Act
	let paused = l.context_paused(run.id, Failure::SummaryInvalid).await;

	// Assert: the projection stays unsummarized and the attempt is recorded as invalid.
	assert!(paused.context.execution_summary.is_none());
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
			.all(|u| u.estimated_tokens <= WINDOW as i64)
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

	let l = LongRun::new(runtime, json!({})).await;
	let run_b = l.delegate().await;
	// Queue 2 large assistant turns (~22 KB each): turn 2 still fits under the
	// ~33.6k compaction threshold, and after turn 2's tool result the next
	// `Thinking` step enters the Summary Stage to fold turn 1.
	for n in 0..2 {
		let text = format!("reasoning{n} ").repeat(2000);
		l.call(
			&format!("call-{n}"),
			"plugin_0",
			json!({"n":n}),
			Some(&text),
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
	let (status, created_a) = common::post(
		&l.app,
		&l.token,
		"/api/threads",
		json!({
			"title":"Summary outage opener",
			"request":"Reply",
			"target":{"id":"research","version":AGENT_VERSION},
			"target_kind":"agent"
		}),
	)
	.await;
	assert_eq!(status, 200, "{created_a}");
	let thread_a = Uuid::parse_str(created_a["id"].as_str().unwrap()).unwrap();
	let run_a_id =
		l.f.store
			.runs(&TEST_FIXTURE)
			.await
			.unwrap()
			.into_iter()
			.find(|r| r.thread_id == thread_a)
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
			let RunState::Waiting(wait) = &mut b.state else {
				panic!("wake {wake}: expected Outage Wait before waking, got {b:?}");
			};
			let WaitingState::Outage { wake_at, .. } = wait.as_mut() else {
				panic!("wake {wake}: expected Outage Wait, got {wait:?}");
			};
			*wake_at = chrono::Utc::now();
			let pending = b
				.worker_snapshot("execution.outage_waiting")
				.unwrap()
				.pending;
			sqlx::query(
				"UPDATE task_executions SET pending = $1 \
				 WHERE id = $2 AND set_config('aidash.input_ledger_worker','true',true)='true'",
			)
			.bind(pending)
			.bind(run_b.id)
			.execute(l.f.store.pool.fixture_driver())
			.await
			.unwrap();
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
		if let RunState::Waiting(wait) = &mut b.state
			&& let WaitingState::Outage { wake_at, .. } = wait.as_mut()
		{
			*wake_at = chrono::Utc::now();
			let pending = b
				.worker_snapshot("execution.outage_waiting")
				.unwrap()
				.pending;
			sqlx::query(
				"UPDATE task_executions SET pending = $1 \
				 WHERE id = $2 AND set_config('aidash.input_ledger_worker','true',true)='true'",
			)
			.bind(pending)
			.bind(run_b.id)
			.execute(l.f.store.pool.fixture_driver())
			.await
			.unwrap();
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
