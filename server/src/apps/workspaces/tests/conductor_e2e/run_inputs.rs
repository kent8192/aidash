//! ADR 0221 E2E: Run Inputs, Work Queue item delivery, and sibling-item Thread snapshot isolation.
//!
//! Exercises the real worker (`Harness::worker_once`), the queue evaluator
//! (`work_queue_evaluation_pass`), the local scripted LLM provider (`StubRouter`),
//! PostgreSQL, and the authenticated HTTP APIs.

use super::work_queue_items::{
	PAGES_QUEUE, RouterPlan, answer_human, install_router, item_record, item_runs_and_tasks,
	ocr_topology, pending_human_request_matching, queue_summary, tick_until_card, tick_until_pred,
};
use super::*;
use aidash_domain::RunPhase;
use aidash_server::database::native::query_scalar;
use common::native_application as fixture;
use reinhardt::query::{Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder};
use std::collections::BTreeSet;

#[derive(Clone, Default)]
struct ProvenanceWarnCapture(Arc<Mutex<Vec<String>>>);

struct WarningFields(String);

impl tracing::field::Visit for WarningFields {
	fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
		use std::fmt::Write;
		let _ = write!(self.0, "{}={value:?} ", field.name());
	}
}

impl tracing::Subscriber for ProvenanceWarnCapture {
	fn register_callsite(
		&self,
		_: &'static tracing::Metadata<'static>,
	) -> tracing::subscriber::Interest {
		tracing::subscriber::Interest::sometimes()
	}

	fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
		Some(tracing::level_filters::LevelFilter::WARN)
	}

	fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
		*metadata.level() <= tracing::Level::WARN && metadata.target().starts_with("aidash")
	}

	fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
		tracing::span::Id::from_u64(1)
	}

	fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

	fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

	fn event(&self, event: &tracing::Event<'_>) {
		let mut fields = WarningFields(format!("target={} ", event.metadata().target()));
		event.record(&mut fields);
		self.0.lock().unwrap().push(fields.0);
	}

	fn enter(&self, _: &tracing::span::Id) {}

	fn exit(&self, _: &tracing::span::Id) {}
}

async fn capture_missing_run_input_warnings<T>(
	future: impl std::future::Future<Output = T>,
) -> (T, Vec<String>) {
	use tracing::instrument::WithSubscriber;
	let capture = ProvenanceWarnCapture::default();
	let output = future
		.with_subscriber(tracing::Dispatch::new(capture.clone()))
		.await;
	let warnings = capture
		.0
		.lock()
		.unwrap()
		.iter()
		.filter(|line| line.contains("Run Input missing"))
		.cloned()
		.collect();
	(output, warnings)
}

async fn assert_runs_finished_without_recheck_pause(s: &Scenario, runs: &[Run]) {
	let (status, list) = common::get(
		&s.app,
		&s.token,
		&format!("/api/threads/{}/executions", s.thread),
	)
	.await;
	assert_eq!(status, 200, "{list}");

	let mut ids: BTreeSet<Uuid> = runs.iter().map(|r| r.id).collect();
	ids.insert(s.run);
	for id in ids {
		let (status, body) = common::get(&s.app, &s.token, &format!("/api/executions/{id}")).await;
		assert_eq!(
			status, 200,
			"run {id} was hidden or refused by Read Recheck: {body}"
		);
		// A member that returned its work stays in a team wait until the Card closes.
		let finished = body["run"]["phase"] == "COMPLETED"
			|| (body["run"]["phase"] == "WAITING" && body["run"]["recovery"]["team_wait"] == true);
		assert!(
			finished,
			"run {id} neither completed nor returned to a team wait: {body}"
		);
		assert_ne!(
			body["run"]["control"], "PAUSED",
			"run {id} paused on Read Recheck: {body}"
		);
		// A member the closing Card cancelled ended normally; only a
		// failure or a wait left behind is an error here (#1848).
		let terminal = &body["run"]["causes"]["terminal_cause"];
		assert!(
			body["run"]["causes"]["current_wait"].is_null()
				&& (terminal.is_null() || terminal["kind"] == "cancelled"),
			"run {id} recorded an error: {body}"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn item_participant_reads_delivered_notice_and_item_post_without_missing_input_or_recheck_pause(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let doc = ocr_topology();
	let mut plan = RouterPlan::new(
		&["reader", "reviewer"],
		&["feeder", "reader", "reviewer", "collector"],
	);
	plan.conductor = VecDeque::from([
		call(
			"goal_propose",
			json!({"goal": "Verify item notice and Item Thread post delivery."}),
		),
		call("topology_apply", json!({"document": doc.to_string()})),
		call("work_handoff", json!({"instruction": "Process page 1."})),
		say("Page 1 reviewed and collected."),
	]);
	plan.members.insert(
		"feeder".into(),
		VecDeque::from([
			call(
				"queue_enqueue",
				json!({
					"queue": PAGES_QUEUE,
					"wave": "adr-0218-delivery",
					"final": true,
					"items": [{
						"item_id": "page-1",
						"instruction": "Read page 1 and verify with reviewer."
					}]
				}),
			),
			say("Feeder received wave manifest and finished."),
		]),
	);
	plan.members.insert(
		"collector".into(),
		VecDeque::from([call(
			"work_return",
			json!({"content": "Collected page-1 reviewed."}),
		)]),
	);
	plan.item_seats.insert(
		("page-1".into(), "reader".into()),
		VecDeque::from([
			call(
				"ask",
				json!({
					"thread": "review",
					"to": "reviewer",
					"content": "Item post: verify page-1 sum 100."
				}),
			),
			// Turn 2 reads the delivered notice and reviewer's Item Thread reply into
			// authorization_run_reads; Turn 3 then re-runs step-admission Read Recheck over them.
			call(
				"human_request",
				json!({
					"kind": "QUESTION",
					"prompt": "Confirm reader saw item post before passing."
				}),
			),
			call("pass", json!({"content": "Page 1 reviewed output (100)."})),
		]),
	);
	plan.item_seats.insert(
		("page-1".into(), "reviewer".into()),
		VecDeque::from([call(
			"work_return",
			json!({"content": "Item post reply: page-1 verified at 100."}),
		)]),
	);

	let shared = Arc::new(Mutex::new(plan));
	let ((scenario, runs, finished), warnings) = capture_missing_run_input_warnings(async {
		let scenario = Scenario::open(&fixture, false, Vec::new()).await;
		install_router(&scenario, shared.clone());

		tick_until_pred(
			&scenario,
			"reader pauses on confirmation after reading Item Thread post",
			300,
			|| async {
				pending_human_request_matching(
					&scenario,
					"Confirm reader saw item post before passing.",
				)
				.await
				.is_some()
			},
		)
		.await;
		let hold = pending_human_request_matching(
			&scenario,
			"Confirm reader saw item post before passing.",
		)
		.await
		.expect("reader confirmation request");
		answer_human(&scenario, hold, "Proceed to pass.").await;

		let done_card = tick_until_card(&scenario, "page-1 completed", 300, |c| {
			let q = queue_summary(c, PAGES_QUEUE);
			q["completed"] == 1 && q["running"] == 0
		})
		.await;
		let done_summary = queue_summary(&done_card, PAGES_QUEUE);
		assert_eq!(done_summary["failed"], 0, "{done_summary}");
		assert_eq!(done_summary["cancelled"], 0, "{done_summary}");
		assert_eq!(
			item_record(&done_card, PAGES_QUEUE, "page-1")["status"],
			"completed"
		);

		let finished = scenario.until(RunPhase::Completed).await;
		assert!(
			finished.causes.current_wait.is_none(),
			"{:?}",
			finished.causes
		);
		let (_, runs) = item_runs_and_tasks(&scenario, PAGES_QUEUE, "page-1").await;
		(scenario, runs, finished)
	})
	.await;

	assert!(
		warnings.is_empty(),
		"unexpected Run Input missing warnings: {warnings:?}"
	);
	assert_eq!(finished.phase(), RunPhase::Completed);
	assert!(!runs.is_empty());
	assert_runs_finished_without_recheck_pause(&scenario, &runs).await;
	// The feeder submits the page and the reader asks the reviewer. Only
	// a Task the Subnode creator handed over may cut the producer walk.
	let mut saw_member_handoff = false;
	for member in &runs {
		let published = |column: &'static str| {
			Query::select()
				.column(column)
				.from("authorization_publications")
				.and_where(Expr::col("resource_kind").eq("task"))
				.and_where(Expr::col("resource_id").eq(Expr::value(member.task_id)))
				.to_string(PostgresQueryBuilder)
		};
		let producer: Uuid = query_scalar(&published("producer_run_id"))
			.scalar_one(scenario.runtime.store.pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap();
		let audience: String = query_scalar(&published("audience_scope"))
			.scalar_one(scenario.runtime.store.pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap();
		let creator = producer == scenario.run;
		saw_member_handoff |= !creator;
		// The item reaches its Participants. A Task that one of them claimed from
		// another is its Run's own (ADR 0221).
		assert!(
			audience == "item" || (!creator && audience == "run"),
			"Item Task {} handed over by {producer} reaches {audience}",
			member.task_id
		);
		let walk: String = query_scalar(
			&Query::select()
				.column("walk")
				.from("authorization_run_inputs")
				.and_where(Expr::col("run_id").eq(Expr::value(member.id)))
				.and_where(Expr::col("resource_kind").eq("task"))
				.and_where(Expr::col("resource_id").eq(Expr::value(member.task_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(scenario.runtime.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		assert_eq!(
			walk,
			if creator { "cut" } else { "producer" },
			"Item Task {} handed over by {producer}",
			member.task_id
		);
	}
	assert!(saw_member_handoff, "the page has a Participant producer");

	let guard = shared.lock().unwrap();
	let reader_prompts = &guard.seen_prompts[&("reader".into(), Some("page-1".into()))];
	assert_eq!(
		reader_prompts.len(),
		3,
		"reader must proceed through turn 3 after Read Recheck: {reader_prompts:?}"
	);
	assert!(
		reader_prompts[1].contains("Item post reply: page-1 verified at 100."),
		"reader did not see reviewer's Item Thread post: {:?}",
		reader_prompts[1]
	);
	assert!(
		guard.seen_prompts[&("reviewer".into(), Some("page-1".into()))][0]
			.contains("Item post: verify page-1 sum 100.")
	);
	assert!(
		guard.seen_prompts[&("collector".into(), None)][0]
			.contains("Page 1 reviewed output (100).")
	);
	assert_eq!(guard.item_judge_calls.get("page-1").copied(), Some(1));
}

#[rstest::rstest]
#[tokio::test]
async fn sibling_item_ordinary_update_stays_out_of_first_item_snapshot_and_causes_no_refusal(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	const SIBLING_UPDATE: &str = "Sibling page-2 ordinary update must stay isolated.";

	let doc = ocr_topology();
	let mut plan = RouterPlan::new(
		&["reader", "reviewer"],
		&["feeder", "reader", "reviewer", "collector"],
	);
	plan.conductor = VecDeque::from([
		call(
			"goal_propose",
			json!({"goal": "Isolate sibling ordinary updates across items."}),
		),
		call("topology_apply", json!({"document": doc.to_string()})),
		call(
			"work_handoff",
			json!({"instruction": "Process pages 1 and 2."}),
		),
		call(
			"human_request",
			json!({
				"kind": "QUESTION",
				"prompt": "Hold Conductor until sibling isolation check finishes."
			}),
		),
		// An answer while the team still works does not complete the Card (ADR 0195), so
		// the Conductor may have to give it again.
		say("Both items completed without cross-item snapshot leaks."),
		say("Both items completed without cross-item snapshot leaks."),
	]);
	plan.members.insert(
		"feeder".into(),
		VecDeque::from([
			call(
				"queue_enqueue",
				json!({
					"queue": PAGES_QUEUE,
					"wave": "adr-0218-isolation",
					"final": true,
					"items": [
						{"item_id": "page-1", "instruction": "Read page 1 total 100."},
						{"item_id": "page-2", "instruction": "Read page 2 total 200."}
					]
				}),
			),
			say("Feeder received wave manifest and finished."),
		]),
	);
	plan.members.insert(
		"collector".into(),
		VecDeque::from([
			call(
				"work_return",
				json!({"content": "Collected page-2 reviewed."}),
			),
			call(
				"work_return",
				json!({"content": "Collected page-1 reviewed."}),
			),
		]),
	);
	plan.item_seats.insert(
		("page-1".into(), "reader".into()),
		VecDeque::from([
			call(
				"ask",
				json!({"thread": "review", "to": "reviewer", "content": "Verify page-1 total 100."}),
			),
			call("pass", json!({"content": "Page 1 reviewed output."})),
		]),
	);
	plan.item_seats.insert(
		("page-1".into(), "reviewer".into()),
		VecDeque::from([
			call(
				"human_request",
				json!({
					"kind": "QUESTION",
					"prompt": "Hold page-1 reviewer until page-2 posts ordinary update."
				}),
			),
			call(
				"work_return",
				json!({"content": "Page-1 review approved (100)."}),
			),
		]),
	);
	plan.item_seats.insert(
		("page-2".into(), "reader".into()),
		VecDeque::from([
			call(
				"ask",
				json!({"thread": "review", "to": "reviewer", "content": "Verify page-2 total 200."}),
			),
			call("pass", json!({"content": "Page 2 reviewed output."})),
		]),
	);
	let mut sibling_reply = call(
		"work_return",
		json!({"content": "Page-2 review approved (200)."}),
	);
	sibling_reply["content"] = json!(SIBLING_UPDATE);
	plan.item_seats.insert(
		("page-2".into(), "reviewer".into()),
		VecDeque::from([sibling_reply]),
	);

	let shared = Arc::new(Mutex::new(plan));
	let ((scenario, p1_runs, p2_runs, update_id, finished), warnings) =
		capture_missing_run_input_warnings(async {
			let scenario = Scenario::open(&fixture, false, Vec::new()).await;
			install_router(&scenario, shared.clone());

			// Let page-2 post its ordinary update and finish while page-1 reviewer is parked,
			// so page-1 reviewer and reader both build Turn 2 Thread snapshots afterward.
			tick_until_card(
				&scenario,
				"page-2 completed while page-1 reviewer holds",
				300,
				|c| item_record(c, PAGES_QUEUE, "page-2")["status"] == "completed",
			)
			.await;
			tick_until_pred(
				&scenario,
				"page-1 reviewer holding on human request",
				250,
				|| async {
					pending_human_request_matching(
						&scenario,
						"Hold page-1 reviewer until page-2 posts ordinary update.",
					)
					.await
					.is_some()
				},
			)
			.await;

			let update_id: Uuid = query_scalar(
				&Query::select()
					.column("id")
					.from("messages")
					.and_where(Expr::col("content").eq(SIBLING_UPDATE))
					.and_where(Expr::col("completion").is_null())
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(scenario.runtime.store.pool.in_scope(&TEST_FIXTURE))
			.await
			.expect("sibling ordinary update must exist before page-1 resumes");

			let hold = pending_human_request_matching(
				&scenario,
				"Hold page-1 reviewer until page-2 posts ordinary update.",
			)
			.await
			.expect("page-1 reviewer hold request");
			answer_human(&scenario, hold, "Proceed.").await;

			let done_card = tick_until_card(&scenario, "both items completed", 300, |c| {
				let q = queue_summary(c, PAGES_QUEUE);
				q["completed"] == 2 && q["running"] == 0
			})
			.await;
			let done_summary = queue_summary(&done_card, PAGES_QUEUE);
			assert_eq!(done_summary["failed"], 0, "{done_summary}");
			assert_eq!(done_summary["cancelled"], 0, "{done_summary}");

			tick_until_pred(
				&scenario,
				"Conductor holding after both items complete",
				250,
				|| async {
					pending_human_request_matching(
						&scenario,
						"Hold Conductor until sibling isolation check finishes.",
					)
					.await
					.is_some()
				},
			)
			.await;
			let conductor_hold = pending_human_request_matching(
				&scenario,
				"Hold Conductor until sibling isolation check finishes.",
			)
			.await
			.expect("Conductor hold request");
			answer_human(&scenario, conductor_hold, "Done.").await;

			let finished = scenario.until(RunPhase::Completed).await;
			assert!(
				finished.causes.current_wait.is_none(),
				"{:?}",
				finished.causes
			);

			let (_, p1_runs) = item_runs_and_tasks(&scenario, PAGES_QUEUE, "page-1").await;
			let (_, p2_runs) = item_runs_and_tasks(&scenario, PAGES_QUEUE, "page-2").await;
			(scenario, p1_runs, p2_runs, update_id, finished)
		})
		.await;

	assert!(
		warnings.is_empty(),
		"unexpected Run Input missing warnings: {warnings:?}"
	);
	assert_eq!(finished.phase(), RunPhase::Completed);

	let author: Uuid = query_scalar(
		&Query::select()
			.column("run_id")
			.from("messages")
			.and_where(Expr::col("id").eq(Expr::value(update_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(scenario.runtime.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	let readers: Vec<Uuid> = query_scalar(
		&Query::select()
			.column("run_id")
			.from("authorization_run_reads")
			.and_where(
				Expr::col("resource_id")
					.eq(Expr::value(update_id))
					.or(Expr::col("resource_id").eq(Expr::value(author))),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(scenario.runtime.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert!(!p1_runs.is_empty());
	assert!(
		p1_runs.iter().all(|run| !readers.contains(&run.id)),
		"first item Run recorded sibling ordinary update or its author as a read: {readers:?}"
	);

	let mut all_runs = p1_runs;
	all_runs.extend(p2_runs);
	assert_runs_finished_without_recheck_pause(&scenario, &all_runs).await;

	let guard = shared.lock().unwrap();
	for role in ["reader", "reviewer"] {
		let prompts = &guard.seen_prompts[&(role.into(), Some("page-1".into()))];
		assert!(
			prompts.len() >= 2,
			"expected multiple turns for page-1 {role}: {prompts:?}"
		);
		for prompt in prompts {
			assert!(
				!prompt.contains(SIBLING_UPDATE),
				"sibling ordinary update leaked into page-1 {role} Thread snapshot: {prompt}"
			);
			assert!(
				!prompt.contains("Page-2 review approved (200)."),
				"sibling item return leaked into page-1 {role}: {prompt}"
			);
		}
	}
}
