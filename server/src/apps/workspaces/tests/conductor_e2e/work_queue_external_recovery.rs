//! #1588 and #1607 fail-first E2E scenarios:
//! - #1588: undelivered downstream Work Queue results when the receiving
//!   Participant Run is closing/terminal/missing, healthy sibling isolation,
//!   restart durability, non-replay to other seats, and idempotent recovery.
//! - #1607: external-to-item shared expert ending (normally or via lease
//!   recovery exhaustion) while holding open item Asks, without synthesizing
//!   implicit replies, forcing judgment, or stalling unaffected siblings.

use super::*;
use aidash_domain::{Task, TaskStatus, run_input::TEAM_NOTICE_PREFIX};
use aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass;
use aidash_server::database::native::{query, query_scalar};
use aidash_server::database::test_root;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use std::collections::{BTreeMap, BTreeSet};

const PAGES_QUEUE: &str = "pages";
const SIBLING_QUEUE: &str = "sibling";
const MET_JSON: &str = r#"{"verdict":"met","reason":"The work satisfied its criteria."}"#;

// ---------------------------------------------------------------------------
// Topologies
// ---------------------------------------------------------------------------

/// Feeder -> Queue `pages` (`reader`) -> `collector`, plus independent sibling
/// Queue `sibling` (`sibling_reader`) -> `sibling_collector`.
fn parallel_queues_topology(sibling_recipient: &str) -> Value {
	json!({
		"participants": [
			{"id": "feeder", "agent": "research@1.0.0", "why": "Submits waves to both queues"},
			{"id": "reader", "agent": "research@1.0.0", "why": "Processes pages queue items"},
			{"id": "collector", "agent": "research@1.0.0", "why": "Collects completed pages items"},
			{"id": "sibling_reader", "agent": "research@1.0.0", "why": "Processes sibling queue items"},
			{"id": sibling_recipient, "agent": "research@1.0.0", "why": "Collects completed sibling items"}
		],
		"threads": [
			{"id": "feed_pages", "participants": ["feeder", "reader"], "writers": ["feeder", "reader"], "ask": [], "pass": [["feeder", "reader"]], "why": "Feeder submits to pages"},
			{"id": "collect_pages", "participants": ["reader", "collector"], "writers": ["reader", "collector"], "ask": [], "pass": [["reader", "collector"]], "why": "Reader passes pages items to collector"},
			{"id": "feed_sibling", "participants": ["feeder", "sibling_reader"], "writers": ["feeder", "sibling_reader"], "ask": [], "pass": [["feeder", "sibling_reader"]], "why": "Feeder submits to sibling"},
			{"id": "collect_sibling", "participants": ["sibling_reader", sibling_recipient], "writers": ["sibling_reader", sibling_recipient], "ask": [], "pass": [["sibling_reader", sibling_recipient]], "why": "Sibling reader passes to sibling collector"}
		],
		"load_balancing": [
			{
				"queue": PAGES_QUEUE,
				"members": ["reader"],
				"completion_criteria": "Process page and pass to collector.",
				"why": "Isolate each page in the pages queue"
			},
			{
				"queue": SIBLING_QUEUE,
				"members": ["sibling_reader"],
				"completion_criteria": "Process sibling page and pass to sibling collector.",
				"why": "Keep sibling queue isolated from pages collector failures"
			}
		],
		"entry_points": ["feeder"],
		"exit_points": ["collector", sibling_recipient],
		"why_entry_exit": "Feeder dispatches waves and each collector gathers its own queue"
	})
}

/// Feeder -> Queue `pages` (`reader` optionally asks outside `expert`) -> `collector`.
fn consult_topology() -> Value {
	json!({
		"participants": [
			{"id": "feeder", "agent": "research@1.0.0", "why": "Submits waves of pages"},
			{"id": "reader", "agent": "research@1.0.0", "why": "Processes one page and consults expert"},
			{"id": "expert", "agent": "research@1.0.0", "why": "Shared outside expert answering item asks"},
			{"id": "collector", "agent": "research@1.0.0", "why": "Collects finished pages"}
		],
		"threads": [
			{"id": "feed", "participants": ["feeder", "reader"], "writers": ["feeder", "reader"], "ask": [], "pass": [["feeder", "reader"]], "why": "Feeder submits pages"},
			{"id": "consult", "participants": ["reader", "expert"], "writers": ["reader", "expert"], "ask": [["reader", "expert"]], "pass": [], "why": "Exit reader asks outside expert"},
			{"id": "collect", "participants": ["reader", "collector"], "writers": ["reader", "collector"], "ask": [], "pass": [["reader", "collector"]], "why": "Reader delivers to collector"}
		],
		"load_balancing": [{
			"queue": PAGES_QUEUE,
			"members": ["reader"],
			"completion_criteria": "Consult expert when needed and pass output to collector.",
			"why": "Run each page independently while sharing an outside expert"
		}],
		"entry_points": ["feeder"],
		"exit_points": ["collector"],
		"why_entry_exit": "Feeder starts waves and Collector returns to Conductor"
	})
}

// ---------------------------------------------------------------------------
// Prompt / tool / notice extractors
// ---------------------------------------------------------------------------

/// Recovery and reminder turns can trigger compaction even when the
/// scripted participant would otherwise have made its final call.
fn summary_reply(body: &Value) -> Option<Value> {
	if body["response_format"]["json_schema"]["name"] != "execution_summary" {
		// Several queue notices can fill a page of Run inputs. The harness
		// then withholds task tools until it has a cumulative summary. These
		// fixtures only deliver team results on that path.
		// A Goal judge sees prior catch-up instructions in the transcript,
		// but its own request has no tools and must return a verdict.
		let tools = tool_names(body);
		if tools.is_empty() || tools.iter().any(|name| name == "goal_propose") {
			return None;
		}
		return user_text_leaves(body)
			.iter()
			.any(|text| text.starts_with("Run-message catch-up:"))
			.then(|| say("Process the requested pages and check each recipient's delivery."));
	}
	execution_summary_reply(
		body,
		"Check the Work Queue ledger for outstanding requests and deliveries.",
	)
}

fn extract_messages(body: &Value) -> (String, String) {
	let mut all = Vec::new();
	let mut last_user = String::new();
	for msg in body["messages"].as_array().into_iter().flatten() {
		let text = message_text_content(&msg["content"]);
		if !text.is_empty() {
			if msg["role"] == "user" {
				last_user = text.clone();
			}
			all.push(text);
		}
		if let Some(calls) = msg["tool_calls"].as_array() {
			for tc in calls {
				all.push(tc.to_string());
			}
		}
	}
	(all.join("\n---\n"), last_user)
}

fn collect_string_leaves(value: &Value, out: &mut Vec<String>) {
	match value {
		Value::String(s) => {
			if let Ok(nested) = serde_json::from_str::<Value>(s)
				&& (nested.is_object() || nested.is_array())
			{
				collect_string_leaves(&nested, out);
			} else {
				out.push(s.clone());
			}
		}
		Value::Array(items) => {
			for item in items {
				collect_string_leaves(item, out);
			}
		}
		Value::Object(map) => {
			for val in map.values() {
				collect_string_leaves(val, out);
			}
		}
		_ => {}
	}
}

fn user_text_leaves(body: &Value) -> Vec<String> {
	let mut leaves = Vec::new();
	for msg in body["messages"].as_array().into_iter().flatten() {
		if msg["role"] != "user" {
			continue;
		}
		collect_string_leaves(&msg["content"], &mut leaves);
	}
	leaves
}

fn extract_delivery_refs(body: &Value) -> Vec<Uuid> {
	let mut seen = BTreeSet::new();
	let mut ordered = Vec::new();
	for leaf in user_text_leaves(body) {
		for line in leaf.lines() {
			if let Some(raw) = line.trim().strip_prefix("delivery_ref:")
				&& let Ok(id) = Uuid::parse_str(raw.trim())
				&& seen.insert(id)
			{
				ordered.push(id);
			}
		}
	}
	ordered
}

fn tool_results_for(body: &Value, tool_name: &str) -> Vec<Value> {
	let messages = body["messages"].as_array().into_iter().flatten();
	let mut call_names: BTreeMap<String, String> = BTreeMap::new();
	let mut out = Vec::new();
	for msg in messages {
		if msg["role"] == "assistant" {
			for tc in msg["tool_calls"].as_array().into_iter().flatten() {
				if let (Some(id), Some(name)) = (tc["id"].as_str(), tc["function"]["name"].as_str())
				{
					call_names.insert(id.to_owned(), name.to_owned());
				}
			}
			continue;
		}
		if msg["role"] != "tool" {
			continue;
		}
		let raw = match msg["content"].as_str() {
			Some(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| Value::String(s.into())),
			None => msg["content"].clone(),
		};
		let provenance_tool = raw["provenance"]["tool"].as_str();
		let matched_by_id = msg["tool_call_id"]
			.as_str()
			.and_then(|id| call_names.get(id))
			.is_some_and(|name| name == tool_name);
		if provenance_tool == Some(tool_name) || matched_by_id {
			out.push(raw.get("content").cloned().unwrap_or(raw));
		}
	}
	out
}

fn prompt_id<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
	let (_, rest) = text.split_once(marker)?;
	let id = rest
		.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.'))
		.next()?;
	(!id.is_empty()).then_some(id)
}

fn item_id_from_text(text: &str) -> Option<String> {
	prompt_id(text, "Item ID: ").map(str::to_owned)
}

fn judge_item_id(last_user_text: &str) -> Option<String> {
	let payload: Value = serde_json::from_str(last_user_text).ok()?;
	let queue = payload.get("queue")?.as_str()?;
	let item_id = payload.get("item_id")?.as_str()?;
	(!queue.is_empty() && !item_id.is_empty()).then(|| item_id.to_owned())
}

fn participant_from_text(text: &str, participants: &[String]) -> Option<String> {
	let own = prompt_id(text, "Participant ID: ");
	participants
		.iter()
		.filter_map(|id| {
			let marker = format!("Your Participant id is {id}.");
			let ordinary = text.find(&marker);
			let queued = own
				.filter(|name| *name == id)
				.and_then(|_| text.find("Participant ID: "));
			ordinary.into_iter().chain(queued).min().map(|at| (at, id))
		})
		.min_by_key(|(at, _)| *at)
		.map(|(_, id)| id.clone())
}

fn tool_names(body: &Value) -> Vec<String> {
	body["tools"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|t| t["function"]["name"].as_str().map(str::to_owned))
		.collect()
}

// ---------------------------------------------------------------------------
// Harness, Card, HTTP, and Ledger helpers
// ---------------------------------------------------------------------------

fn harness_for(runtime: &Federation) -> Harness {
	Harness {
		federation: runtime.clone(),
	}
}

async fn tick_until_eval_pred<F, Fut>(s: &Scenario, what: &str, max_ticks: usize, mut done: F)
where
	F: FnMut() -> Fut,
	Fut: std::future::Future<Output = bool>,
{
	let worker = harness_for(&s.runtime);
	let mut idle = 0;
	for _ in 0..max_ticks {
		if done().await {
			return;
		}
		if !Box::pin(worker.worker_once()).await.unwrap() {
			Box::pin(work_queue_evaluation_pass(&s.runtime, Utc::now()))
				.await
				.unwrap();
			idle += 1;
			if idle > 6 {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(150)).await;
		} else {
			idle = 0;
		}
	}
	panic!("never reached: {what}; card={}", s.card().await);
}

async fn tick_until_card(
	s: &Scenario,
	what: &str,
	max_ticks: usize,
	reached: impl Fn(&Value) -> bool,
) -> Value {
	let worker = harness_for(&s.runtime);
	let mut idle = 0;
	for _ in 0..max_ticks {
		let card = s.card().await;
		if card["work_queues"].as_array().is_some_and(|qs| {
			qs.iter()
				.any(|q| q["items"].as_array().is_some_and(|items| !items.is_empty()))
		}) && reached(&card)
		{
			return card;
		}
		if !Box::pin(worker.worker_once()).await.unwrap() {
			Box::pin(work_queue_evaluation_pass(&s.runtime, Utc::now()))
				.await
				.unwrap();
			idle += 1;
			if idle > 6 {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(150)).await;
		} else {
			idle = 0;
		}
	}
	panic!("card never reached {what}: {}", s.card().await);
}

async fn drain_worker(runtime: &Federation) {
	let worker = harness_for(runtime);
	for _ in 0..100 {
		if !Box::pin(worker.worker_once()).await.unwrap() {
			return;
		}
	}
	panic!("worker did not become idle");
}

fn queue_summary<'a>(card: &'a Value, queue: &str) -> &'a Value {
	card["work_queues"]
		.as_array()
		.and_then(|qs| qs.iter().find(|q| q["queue"] == queue))
		.unwrap_or_else(|| panic!("missing queue {queue} in {card}"))
}

fn item_record<'a>(card: &'a Value, queue: &str, item_id: &str) -> &'a Value {
	queue_summary(card, queue)["items"]
		.as_array()
		.and_then(|items| items.iter().find(|it| it["item_id"] == item_id))
		.unwrap_or_else(|| panic!("missing item {item_id} in {card}"))
}

fn ask_request_id(item: &Value) -> Option<String> {
	item["history"].as_array().and_then(|events| {
		events.iter().rev().find_map(|ev| {
			(ev["operation"] == "ask")
				.then(|| ev["request_id"].as_str().map(str::to_owned))
				.flatten()
		})
	})
}

/// Recovery never refused to redeliver an Ask the expert's live Run received.
/// The queue history keeps every refusal, so checking at the end covers each
/// recheck of the scenario, with structured delivery records or (phase 1 of
/// ADR 0239) legacy ones linked by their keys.
async fn assert_no_redelivery_refusal(scenario: &Scenario, items: &[&str]) {
	let card = scenario.card().await;
	for item_id in items {
		let item = item_record(&card, PAGES_QUEUE, item_id);
		assert!(
			!item["history"].as_array().is_some_and(|events| events
				.iter()
				.any(|event| event["operation"] == "expert_redelivery_refused")),
			"a delivered Ask must stay verifiable: {item}"
		);
	}
}

fn deliver_event_count(item: &Value, recipient: &str) -> usize {
	item["history"]
		.as_array()
		.into_iter()
		.flatten()
		.filter(|ev| ev["operation"] == "deliver" && ev["to"].as_str() == Some(recipient))
		.count()
}

async fn pending_human_request_matching(s: &Scenario, prompt_needle: &str) -> Option<Uuid> {
	let thread_scope = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(
			Expr::col("id")
				.eq(Expr::value(s.thread))
				.or(Expr::col("card_thread_id").eq(Expr::value(s.thread))),
		)
		.to_owned();
	let run_requests = Query::select()
		.column(Alias::new("pending_human_request_id"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("thread_id").in_subquery(thread_scope))
		.and_where(Expr::col("pending_human_request_id").is_not_null())
		.to_owned();
	let sql = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("human_requests"))
		.and_where(Expr::col("id").in_subquery(run_requests))
		.and_where(Expr::col("response").is_null())
		.and_where(Expr::col("prompt").like(format!("%{prompt_needle}%")))
		.order_by(Alias::new("created_at"), Order::Desc)
		.limit(1)
		.to_string(PostgresQueryBuilder);
	query_scalar(&sql)
		.scalar_optional(s.runtime.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap()
}

async fn answer_human(s: &Scenario, request_id: Uuid, text: &str) {
	let (status, body) = common::post(
		&s.app,
		&s.token,
		&format!("/api/human-requests/{request_id}/answer"),
		json!({"answer": text}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
}

async fn wait_and_answer_human(s: &Scenario, prompt_needle: &str, answer: &str) {
	tick_until_eval_pred(
		s,
		&format!("human request {prompt_needle:?}"),
		250,
		|| async move {
			pending_human_request_matching(s, prompt_needle)
				.await
				.is_some()
		},
	)
	.await;
	let req = pending_human_request_matching(s, prompt_needle)
		.await
		.expect("human request exists");
	answer_human(s, req, answer).await;
}

/// All Runs belonging to Participant `seat` under this scenario's Card.
async fn member_runs_for_seat(s: &Scenario, seat: &str) -> Vec<(Task, Run)> {
	let store = &s.runtime.store;
	let marker = format!("Your Participant id is {seat}.");
	let sql = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("card_thread_id").eq(Expr::value(s.thread)))
		.to_string(PostgresQueryBuilder);
	let child_threads: Vec<Uuid> = query_scalar(&sql)
		.scalar_all(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	let mut matched = Vec::new();
	for run in
		aidash_server::database::test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
	{
		if run.id == s.run || !child_threads.contains(&run.thread_id) {
			continue;
		}
		let task = aidash_server::database::test_root(async |outside| {
			store.task(outside, &TEST_FIXTURE, run.task_id).await
		})
		.await
		.unwrap();
		if task.title == seat || task.description.contains(&marker) {
			matched.push((task, run));
		}
	}
	matched.sort_by_key(|(task, _)| task.created_at);
	matched
}

/// Queue delivery ledger entries received by `seat` for `(queue, item_id)` across all its Runs.
async fn seat_queue_notices_for_item(
	s: &Scenario,
	seat: &str,
	queue: &str,
	item_id: &str,
	payload_needle: &str,
) -> Vec<(Uuid, aidash_domain::run_input::RunInput)> {
	let store = &s.runtime.store;
	let key_marker = format!("queue:{queue}:{item_id}:");
	let mut hits = Vec::new();
	for (_, run) in member_runs_for_seat(s, seat).await {
		for input in
			test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
				.await
				.unwrap()
		{
			let matches_key = input.idempotency_key.starts_with(TEAM_NOTICE_PREFIX)
				&& input.idempotency_key.contains(&key_marker);
			let matches_payload = input.idempotency_key.starts_with(TEAM_NOTICE_PREFIX)
				&& !payload_needle.is_empty()
				&& input.content.contains(payload_needle);
			if matches_key || matches_payload {
				hits.push((run.id, input));
			}
		}
	}
	hits
}

async fn item_completion_message_exists(s: &Scenario, item_task: &Task, attempt: u32) -> bool {
	// Completion keys are scoped to the item Task and attempt (#1569).
	let key = format!("wq-item-complete:{}:{attempt}", item_task.id);
	let sql = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("messages"))
		.and_where(Expr::col("thread_id").eq(Expr::value(item_task.thread_id)))
		.and_where(Expr::col("idempotency_key").eq(Expr::value(key)))
		.limit(1)
		.to_string(PostgresQueryBuilder);
	query_scalar::<Uuid>(&sql)
		.scalar_optional(s.runtime.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap()
		.is_some()
}

/// Repeatedly claim and expire leases on `target_run_id` until worker recovery
/// exhausts and `Harness::worker_once` transitions the Run to `RunPhase::Failed`.
async fn exhaust_run_lease_recovery(s: &Scenario, target_run_id: Uuid) {
	let worker = harness_for(&s.runtime);
	for _ in 0..40 {
		let current = aidash_server::database::test_root(async |outside| {
			s.runtime
				.store
				.run(outside, &TEST_FIXTURE, target_run_id)
				.await
		})
		.await
		.unwrap();
		if current.phase() == RunPhase::Failed {
			return;
		}
		let token = Uuid::new_v4();
		if let Some(claimed) = s.runtime.store.lease_run(token, 600).await.unwrap() {
			assert_eq!(
				claimed.id, target_run_id,
				"unexpected due Run claimed while exhausting {target_run_id}: {}",
				claimed.id
			);
			// An expired claim marks a step for isolation. Only admission to
			// an isolated step consumes a recovery. Crash before saving it.
			if claimed.recovery.lease_recoveries > 0 {
				assert!(
					s.runtime
						.store
						.charge_lease_recovery(
							&TEST_FIXTURE,
							claimed.id,
							token,
							claimed.recovery.lease_recoveries + 1
						)
						.await
						.unwrap()
				);
			}
			let sql = Query::update()
				.table(Alias::new("run_leases"))
				.value(
					Alias::new("until"),
					Expr::value(Utc::now() - Span::seconds(5)),
				)
				.and_where(Expr::col("run_id").eq(Expr::value(target_run_id)))
				.to_string(PostgresQueryBuilder);
			query(&sql)
				.execute(s.runtime.store.pool.in_scope(&TEST_FIXTURE))
				.await
				.unwrap();
			continue;
		}
		let _ = Box::pin(worker.worker_once()).await.unwrap();
	}
	let current = aidash_server::database::test_root(async |outside| {
		s.runtime
			.store
			.run(outside, &TEST_FIXTURE, target_run_id)
			.await
	})
	.await
	.unwrap();
	panic!(
		"run {target_run_id} did not fail after lease recovery exhaustion: phase={:?} recoveries={}",
		current.phase(),
		current.recovery.lease_recoveries
	);
}

async fn assert_undelivered_blockage_visible(
	s: &Scenario,
	item: &Value,
	recipient: &str,
	conductor_prompts: &[String],
) {
	assert_eq!(
		deliver_event_count(item, recipient),
		0,
		"must not credit a deliver event without ledger delivery: {item}"
	);
	let conductor_run = aidash_server::database::test_root(async |outside| {
		s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await
	})
	.await
	.unwrap();
	assert!(
		!conductor_run.phase().is_terminal(),
		"Conductor must not complete while delivery to {recipient} is undelivered"
	);
	let item_id = item["item_id"].as_str().unwrap_or("");
	let cond_notified = conductor_received(
		s,
		conductor_prompts,
		&["Work Queue delivery blocked", recipient, item_id],
	)
	.await;
	assert!(
		cond_notified,
		"Conductor did not receive the block for {item_id} and {recipient}"
	);
	assert!(
		item["history"].as_array().is_some_and(|events| events
			.iter()
			.any(|event| event["operation"] == "delivery_blocked" && event["to"] == recipient)),
		"missing blocked delivery: {item}"
	);
}

async fn conductor_received(s: &Scenario, prompts: &[String], needles: &[&str]) -> bool {
	let ledger = test_root(async |outside| {
		s.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, s.run)
			.await
	})
	.await
	.unwrap();
	let in_ledger = ledger
		.iter()
		.any(|input| needles.iter().all(|n| input.content.contains(n)));
	let in_prompts = prompts
		.iter()
		.any(|prompt| needles.iter().all(|n| prompt.contains(n)));
	in_ledger || in_prompts
}

// ===========================================================================
// #1588: Downstream delivery when receiving Collector Run is closing/terminal
// ===========================================================================

#[derive(Default)]
struct CollectorRecoveryState {
	conductor_calls: u32,
	conductor_prompts: Vec<String>,
	conductor_parked_on_block: bool,
	allow_recover_collector: bool,
	conductor_reapplied: bool,
	collector_accepted_p1: bool,
	item_judge_calls: BTreeMap<String, u32>,
	item_turns: BTreeMap<(String, String), usize>,
	seen_item_prompts: BTreeMap<(String, String), Vec<String>>,
	feeder_turn: usize,
	sibling_collector_turn: usize,
	recovered_collector_turn: usize,
	recovered_collector_ref_p1: Option<Uuid>,
	recovered_collector_decide_result: Option<Value>,
}

// The collector must return p0 before it dies. Otherwise that orphaned
// assignment stops the whole team (ADR 0216), before p1 can be delivered.
fn return_warmup() -> Value {
	call(
		"work_return",
		json!({"content":"Collected warmup p0_init."}),
	)
}

async fn warmup_returned(s: &Scenario) -> bool {
	use aidash_domain::{RunState, WaitingState, run_state::ResumeState};
	// The result enters the transcript on wake. Until then the saved
	// continuation identifies the return that parked this Run.
	member_runs_for_seat(s, "collector").await.iter().any(|(_, run)| {
		let RunState::Waiting(wait) = &run.state else { return false; };
		matches!(wait.as_ref(), WaitingState::TaskWait {
			resume: ResumeState::ToolCall(step), ..
		} if run.recovery.team_wait && step.response.tool_calls.iter().any(|call| call.name == "work_return"))
	})
}

/// #1588:
/// 1. `collector` returns `p0_init`, parks, and exhausts worker lease recovery (`RunPhase::Failed`)
///    while `p1` in `pages` and `s1` in `sibling` are still active.
/// 2. `p1` finishes Goal judgment and Fold: its Item Task completes and its keyed completion
///    message exists, while `collector`'s receiving ledger has 0 notices for `p1`.
/// 3. The Card/ledger check must NOT credit a false `deliver` event, must surface visible
///    blockage/outstanding delivery, and must keep the healthy `sibling` queue advancing to
///    `sibling_collector`.
/// 4. Across a fresh `Federation` restart + repeated `work_queue_evaluation_pass`, the
///    outstanding delivery stays durable without repeating judgment/OCR.
/// 5. Once Conductor reapplies the Topology to recover seat `collector`, `p1` is delivered
///    exactly once to the restarted `collector` Run's ledger without duplicate judgment/OCR.
#[rstest::rstest]
#[tokio::test]
async fn exhausted_collector_holds_outstanding_delivery_across_restart_while_sibling_continues_and_recovers_idempotently(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let doc = parallel_queues_topology("sibling_collector");
	let state = Arc::new(Mutex::new(CollectorRecoveryState::default()));
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;

	let known = [
		"feeder",
		"reader",
		"collector",
		"sibling_reader",
		"sibling_collector",
	]
	.map(String::from)
	.to_vec();
	let doc_clone = doc.clone();
	let router_state = state.clone();

	scenario.respond_with(move |body| {
		if let Some(reply) = summary_reply(body) {
			return Some(reply);
		}
		let tools = tool_names(body);
		let (messages_text, last_user_text) = extract_messages(body);
		let mut st = router_state.lock().unwrap();

		if tools.is_empty() && messages_text.contains("You judge whether a task") {
			if let Some(item_id) = judge_item_id(&last_user_text) {
				*st.item_judge_calls.entry(item_id).or_default() += 1;
			}
			return Some(say(MET_JSON));
		}

		if tools.iter().any(|name| name == "goal_propose") {
			st.conductor_calls += 1;
			st.conductor_prompts.push(messages_text);
			return match st.conductor_calls {
				1 => Some(call(
					"goal_propose",
					json!({"goal": "Process pages and sibling queues with durable collector delivery."}),
				)),
				2 => Some(call(
					"topology_apply",
					json!({"document": doc_clone.to_string()}),
				)),
				3 => Some(call(
					"work_handoff",
					json!({"instruction": "Enqueue pages and sibling waves."}),
				)),
				_ => {
					if !st.allow_recover_collector {
						if !st.conductor_parked_on_block {
							st.conductor_parked_on_block = true;
							return Some(call(
								"human_request",
								json!({"kind": "QUESTION", "prompt": "Hold Conductor while collector is terminal."}),
							));
						}
						return Some(call("task_plan_read", json!({})));
					}
					if !st.conductor_reapplied {
						st.conductor_reapplied = true;
						return Some(call(
							"topology_apply",
							json!({"document": doc_clone.to_string(), "revision": 1}),
						));
					}
					if !st.collector_accepted_p1 {
						return Some(call(
							"human_request",
							json!({"kind": "QUESTION", "prompt": "Wait until recovered collector accepts p1."}),
						));
					}
					Some(say(
						"Both queues completed with recovered collector delivery.",
					))
				}
			};
		}

		let participant = participant_from_text(&messages_text, &known)?;
		match participant.as_str() {
			"feeder" => {
				st.feeder_turn += 1;
				match st.feeder_turn {
					1 => Some(call(
						"queue_enqueue",
						json!({
							"queue": PAGES_QUEUE,
							"wave": "pages-wave",
							"final": false,
							"items": [
								{"item_id": "p0_init", "instruction": "Warm collector seat."},
								{"item_id": "p1", "instruction": "OCR page 1 after collector dies."}
							]
						}),
					)),
					2 => Some(call(
						"queue_enqueue",
						json!({
							"queue": SIBLING_QUEUE,
							"wave": "sibling-wave",
							"final": true,
							"items": [
								{"item_id": "s1", "instruction": "OCR healthy sibling s1."}
							]
						}),
					)),
					3 => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold feeder until recovery finishes."}),
					)),
					_ => Some(say("Feeder completed.")),
				}
			}
			"reader" => {
				let item_id = item_id_from_text(&messages_text)?;
				let key = (participant, item_id.clone());
				let turn = {
					let entry = st.item_turns.entry(key.clone()).or_default();
					*entry += 1;
					*entry
				};
				st.seen_item_prompts
					.entry(key)
					.or_default()
					.push(messages_text);
				if item_id == "p0_init" {
					return Some(call("pass", json!({"content": "Warmup p0_init output."})));
				}
				match turn {
					1 => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold p1 until collector fails."}),
					)),
					_ => Some(call("pass", json!({"content": "OCR p1 verified output."}))),
				}
			}
			"sibling_reader" => {
				let item_id = item_id_from_text(&messages_text)?;
				let key = (participant, item_id);
				let turn = {
					let entry = st.item_turns.entry(key.clone()).or_default();
					*entry += 1;
					*entry
				};
				st.seen_item_prompts
					.entry(key)
					.or_default()
					.push(messages_text);
				match turn {
					1 => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold s1 until collector fails."}),
					)),
					_ => Some(call(
						"pass",
						json!({"content": "OCR sibling s1 verified output."}),
					)),
				}
			}
			"sibling_collector" => {
				st.sibling_collector_turn += 1;
				Some(call(
					"work_return",
					json!({"content": "Collected healthy sibling s1."}),
				))
			}
			"collector" => {
				let refs = extract_delivery_refs(body);
				let reads = tool_results_for(body, "queue_delivery_read");
				let decides = tool_results_for(body, "queue_delivery_decide");
				let seen_p1 = messages_text.contains("OCR p1 verified output.");
				if !seen_p1 {
					return Some(return_warmup());
				}
				st.recovered_collector_turn += 1;
				match st.recovered_collector_turn {
					1 => {
						let ref_p1 = *refs
							.last()
							.expect("recovered collector must see p1 delivery_ref");
						st.recovered_collector_ref_p1 = Some(ref_p1);
						Some(call(
							"queue_delivery_read",
							json!({"delivery_ref": ref_p1.to_string()}),
						))
					}
					2 => {
						let read = reads.last().cloned().expect("queue_delivery_read result");
						let v0 = read["version"].as_u64().expect("delivery version");
						Some(call(
							"queue_delivery_decide",
							json!({
								"delivery_ref": st.recovered_collector_ref_p1.unwrap().to_string(),
								"expected_version": v0,
								"decision": "accept",
								"explanation": "Recovered collector accepted p1."
							}),
						))
					}
					_ => {
						st.recovered_collector_decide_result = decides.last().cloned();
						st.collector_accepted_p1 = true;
						Some(call(
							"work_return",
							json!({"content": "Collected p1 after collector recovery."}),
						))
					}
				}
			}
			_ => None,
		}
	});

	// The final enqueue parks the feeder in team_wait. The collector
	// returns the warmup while the two item readers hold their questions.
	tick_until_eval_pred(
		&scenario,
		"p0_init delivered to collector and both item readers parked",
		350,
		|| async {
			warmup_returned(&scenario).await
				&& pending_human_request_matching(&scenario, "Hold p1 until collector fails.")
					.await
					.is_some() && pending_human_request_matching(
				&scenario,
				"Hold s1 until collector fails.",
			)
			.await
			.is_some()
		},
	)
	.await;
	drain_worker(&scenario.runtime).await;

	let collector_runs_initial = member_runs_for_seat(&scenario, "collector").await;
	assert_eq!(collector_runs_initial.len(), 1);
	let dead_collector_run_id = collector_runs_initial[0].1.id;

	// Act 1: Make the collector's scheduled team wait due without giving
	// it another assignment. Crash its worker before it can take a step.
	let mut tx = scenario
		.runtime
		.store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			dead_collector_run_id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					Alias::new("pending"),
					Expr::cust("JSONB_SET(pending, '{data,wake_at}', TO_JSONB(CLOCK_TIMESTAMP()))"),
				)
				.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
					"(id=? AND SET_CONFIG('aidash.input_ledger_worker','true',true)='true')"
						.to_owned(),
					vec![Expr::value(dead_collector_run_id).into()],
				));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	exhaust_run_lease_recovery(&scenario, dead_collector_run_id).await;
	let dead_collector = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, dead_collector_run_id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(dead_collector.phase(), RunPhase::Failed);

	// Act 2: Release p1 (bound to dead collector) and healthy sibling s1.
	let p1_req = pending_human_request_matching(&scenario, "Hold p1 until collector fails.")
		.await
		.unwrap();
	let s1_req = pending_human_request_matching(&scenario, "Hold s1 until collector fails.")
		.await
		.unwrap();
	answer_human(&scenario, p1_req, "Finish p1").await;
	answer_human(&scenario, s1_req, "Finish s1").await;

	// Healthy sibling queue must finish and deliver s1 to sibling_collector regardless of dead collector.
	let mid_card = tick_until_card(&scenario, "p1 judged and sibling s1 delivered", 350, |c| {
		let s_q = queue_summary(c, SIBLING_QUEUE);
		let p1_item = item_record(c, PAGES_QUEUE, "p1");
		s_q["completed"] == 1
			&& p1_item["child_task_id"].is_string()
			&& state.lock().unwrap().item_judge_calls.get("p1").copied() == Some(1)
	})
	.await;

	tick_until_eval_pred(
		&scenario,
		"sibling_collector received and returned s1",
		200,
		|| async {
			!seat_queue_notices_for_item(
				&scenario,
				"sibling_collector",
				SIBLING_QUEUE,
				"s1",
				"OCR sibling s1 verified output.",
			)
			.await
			.is_empty() && state.lock().unwrap().sibling_collector_turn >= 1
		},
	)
	.await;

	// Verify p1 Item Task completed and keyed completion message exists, independently of ledger.
	let p1_mid = item_record(&mid_card, PAGES_QUEUE, "p1");
	let p1_task_id: Uuid = serde_json::from_value(p1_mid["child_task_id"].clone()).unwrap();
	let p1_task = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.task(outside, &TEST_FIXTURE, p1_task_id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(p1_task.status, TaskStatus::Completed, "{p1_task:?}");
	assert!(
		item_completion_message_exists(&scenario, &p1_task, 1).await,
		"keyed completion message for p1 must exist"
	);

	// Assert #1588: collector's receiving ledger has NO notice for p1.
	let p1_ledger_hits = seat_queue_notices_for_item(
		&scenario,
		"collector",
		PAGES_QUEUE,
		"p1",
		"OCR p1 verified output.",
	)
	.await;
	assert!(
		p1_ledger_hits.is_empty(),
		"terminal collector must not have p1 in its receiving ledger: {p1_ledger_hits:?}"
	);

	// Fail-first assertion: topology must NOT credit a `deliver` event when the ledger
	// lacks the keyed notice, and the blockage / outstanding delivery must be visible.
	let cond_prompts_mid = state.lock().unwrap().conductor_prompts.clone();
	assert_undelivered_blockage_visible(&scenario, p1_mid, "collector", &cond_prompts_mid).await;

	// Act 3: Simulate server restart while collector is still terminal, then run evaluation pass.
	let restarted = Federation::inject(&fixture.application.context)
		.await
		.unwrap();
	for _ in 0..3 {
		Box::pin(work_queue_evaluation_pass(&restarted, Utc::now()))
			.await
			.unwrap();
		drain_worker(&restarted).await;
	}
	assert_eq!(
		state.lock().unwrap().item_judge_calls.get("p1").copied(),
		Some(1),
		"restart must not re-judge p1"
	);
	assert_eq!(
		state
			.lock()
			.unwrap()
			.item_turns
			.get(&("reader".into(), "p1".into()))
			.copied(),
		Some(2),
		"restart must not re-run OCR for p1"
	);
	assert!(
		seat_queue_notices_for_item(
			&scenario,
			"collector",
			PAGES_QUEUE,
			"p1",
			"OCR p1 verified output."
		)
		.await
		.is_empty(),
		"p1 must remain unverified in collector ledger after restart while collector is still terminal"
	);

	// Act 4: Authorize recovery of the same seat (`collector`) via topology_apply.
	{
		let mut st = state.lock().unwrap();
		st.allow_recover_collector = true;
	}
	tick_until_eval_pred(
		&scenario,
		"Conductor parked on terminal collector blockage",
		200,
		|| async {
			pending_human_request_matching(&scenario, "Hold Conductor while collector is terminal.")
				.await
				.is_some()
		},
	)
	.await;
	let cond_hold =
		pending_human_request_matching(&scenario, "Hold Conductor while collector is terminal.")
			.await
			.unwrap();
	answer_human(&scenario, cond_hold, "Recover collector seat").await;

	tick_until_eval_pred(
		&scenario,
		"recovered collector received and accepted p1",
		350,
		|| async { state.lock().unwrap().collector_accepted_p1 },
	)
	.await;

	// Run extra evaluation passes to confirm idempotent recovery (no duplicate delivery/judgment/OCR).
	for _ in 0..3 {
		Box::pin(work_queue_evaluation_pass(&restarted, Utc::now()))
			.await
			.unwrap();
		drain_worker(&restarted).await;
	}

	let p1_deliveries_after_recovery = seat_queue_notices_for_item(
		&scenario,
		"collector",
		PAGES_QUEUE,
		"p1",
		"OCR p1 verified output.",
	)
	.await;
	assert_eq!(
		p1_deliveries_after_recovery.len(),
		1,
		"recovered collector must receive p1 in its ledger exactly once: {p1_deliveries_after_recovery:?}"
	);
	assert_ne!(
		p1_deliveries_after_recovery[0].0, dead_collector_run_id,
		"delivery must land on the new recovered collector Run, not the dead Run"
	);

	// Finish feeder and Conductor cleanly.
	if let Some(request) =
		pending_human_request_matching(&scenario, "Hold feeder until recovery finishes.").await
	{
		answer_human(&scenario, request, "Done").await;
	}
	if let Some(cond_wait) =
		pending_human_request_matching(&scenario, "Wait until recovered collector accepts p1.")
			.await
	{
		answer_human(&scenario, cond_wait, "Finish").await;
	}
	let completed = scenario.until(RunPhase::Completed).await;
	assert!(
		completed.causes.current_wait.is_none(),
		"{:?}",
		completed.causes
	);

	let final_card = scenario.card().await;
	let final_p1 = item_record(&final_card, PAGES_QUEUE, "p1");
	assert_eq!(final_p1["status"], "completed", "{final_p1}");
	assert_eq!(
		deliver_event_count(final_p1, "collector"),
		1,
		"p1 must record exactly one deliver event after ledger admission: {final_p1}"
	);
	let guard = state.lock().unwrap();
	assert_eq!(guard.item_judge_calls.get("p1").copied(), Some(1));
	assert_eq!(
		guard.seen_item_prompts[&("reader".into(), "p1".into())].len(),
		2
	);
	assert_eq!(
		guard
			.item_turns
			.get(&("reader".into(), "p1".into()))
			.copied(),
		Some(2),
		"no duplicate OCR after recovery"
	);
	assert_eq!(
		guard
			.recovered_collector_decide_result
			.as_ref()
			.map(|v| &v["state"]),
		Some(&json!("accepted"))
	);
}

#[derive(Default)]
struct MissingCollectorState {
	conductor_calls: u32,
	conductor_prompts: Vec<String>,
	item_judge_calls: BTreeMap<String, u32>,
	item_turns: BTreeMap<(String, String), usize>,
	feeder_turn: usize,
	other_collector_turn: usize,
	attempt_remove_collector: bool,
	removal_sent: bool,
}

/// #1588:
/// When the declared downstream `collector` Run is cancelled/missing, a finished item (`p1`)
/// must NOT credit a false delivery, must NOT replay to another healthy recipient seat
/// (`other_collector`), and must let `other_collector`'s sibling queue finish normally.
#[rstest::rstest]
#[tokio::test]
async fn cancelled_or_missing_collector_blocks_delivery_without_replaying_to_other_seat(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let doc = parallel_queues_topology("other_collector");
	// Keep the Pass valid but give it a new destination. This change must
	// fail because of the outstanding receipt for the original collector.
	let mut without_collector = doc.clone();
	without_collector["participants"][2]["id"] = json!("replacement");
	without_collector["participants"][2]["why"] = json!("Receive pages after cancellation.");
	without_collector["threads"][1] = json!({
		"id":"collect_pages", "participants":["reader","replacement"],
		"writers":["reader","replacement"], "ask":[], "pass":[["reader","replacement"]],
		"why":"The replacement receives subsequent pages."
	});
	without_collector["exit_points"] = json!(["replacement", "other_collector"]);
	without_collector["why_entry_exit"] =
		json!("Replace the cancelled collector and retain the sibling destination.");

	let state = Arc::new(Mutex::new(MissingCollectorState::default()));
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;

	let known = [
		"feeder",
		"reader",
		"collector",
		"sibling_reader",
		"other_collector",
	]
	.map(String::from)
	.to_vec();
	let doc_clone = doc.clone();
	let without_clone = without_collector.clone();
	let router_state = state.clone();

	scenario.respond_with(move |body| {
		if let Some(reply) = summary_reply(body) {
			return Some(reply);
		}
		let tools = tool_names(body);
		let (messages_text, last_user_text) = extract_messages(body);
		let mut st = router_state.lock().unwrap();

		if tools.is_empty() && messages_text.contains("You judge whether a task") {
			if let Some(item_id) = judge_item_id(&last_user_text) {
				*st.item_judge_calls.entry(item_id).or_default() += 1;
			}
			return Some(say(MET_JSON));
		}

		if tools.iter().any(|name| name == "goal_propose") {
			st.conductor_calls += 1;
			st.conductor_prompts.push(messages_text);
			return match st.conductor_calls {
				1 => Some(call(
					"goal_propose",
					json!({"goal": "Keep missing collector blocked without replaying to other_collector."}),
				)),
				2 => Some(call(
					"topology_apply",
					json!({"document": doc_clone.to_string()}),
				)),
				3 => Some(call(
					"work_handoff",
					json!({"instruction": "Run pages and sibling."}),
				)),
				_ => {
					if st.attempt_remove_collector && !st.removal_sent {
						st.removal_sent = true;
						return Some(call(
							"topology_apply",
							json!({"document": without_clone.to_string(), "revision": 1,
								"migration":{"id":"replace-collector","reason":"Replace the cancelled collector.",
									"evidence":"The original collector was cancelled with p1 pending.","mappings":[]}}),
						));
					}
					Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold Conductor after missing-collector test."}),
					))
				}
			};
		}

		let participant = participant_from_text(&messages_text, &known)?;
		match participant.as_str() {
			"feeder" => {
				st.feeder_turn += 1;
				match st.feeder_turn {
					1 => Some(call(
						"queue_enqueue",
						json!({
							"queue": PAGES_QUEUE,
							"wave": "pages-wave",
							"final": false,
							"items": [
								{"item_id": "p0_init", "instruction": "Warm collector."},
								{"item_id": "p1", "instruction": "Finish p1 after collector is cancelled."}
							]
						}),
					)),
					2 => Some(call(
						"queue_enqueue",
						json!({
							"queue": SIBLING_QUEUE,
							"wave": "sibling-wave",
							"final": true,
							"items": [
								{"item_id": "s1", "instruction": "Finish sibling s1."}
							]
						}),
					)),
					_ => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold feeder."}),
					)),
				}
			}
			"reader" => {
				let item_id = item_id_from_text(&messages_text)?;
				let turn = {
					let entry = st
						.item_turns
						.entry((participant, item_id.clone()))
						.or_default();
					*entry += 1;
					*entry
				};
				if item_id == "p0_init" {
					return Some(call("pass", json!({"content": "Warmup p0_init output."})));
				}
				match turn {
					1 => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold p1 until collector is cancelled."}),
					)),
					_ => Some(call(
						"pass",
						json!({"content": "Secret pages p1 result for collector only."}),
					)),
				}
			}
			"sibling_reader" => {
				let item_id = item_id_from_text(&messages_text)?;
				let turn = {
					let entry = st.item_turns.entry((participant, item_id)).or_default();
					*entry += 1;
					*entry
				};
				match turn {
					1 => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold s1 until collector is cancelled."}),
					)),
					_ => Some(call("pass", json!({"content": "Sibling s1 output."}))),
				}
			}
			"other_collector" => {
				st.other_collector_turn += 1;
				Some(call("work_return", json!({"content":"Collected s1 only."})))
			}
			"collector" => Some(return_warmup()),
			_ => None,
		}
	});

	tick_until_eval_pred(
		&scenario,
		"collector woken and p1/s1 parked",
		350,
		|| async {
			warmup_returned(&scenario).await
				&& pending_human_request_matching(
					&scenario,
					"Hold p1 until collector is cancelled.",
				)
				.await
				.is_some() && pending_human_request_matching(
				&scenario,
				"Hold s1 until collector is cancelled.",
			)
			.await
			.is_some()
		},
	)
	.await;

	// Cancel collector Run via public execution control API.
	let collector_runs = member_runs_for_seat(&scenario, "collector").await;
	let collector_run_id = collector_runs[0].1.id;
	let (status, cancelled_body) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/executions/{collector_run_id}/control"),
		json!({"action": "cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{cancelled_body}");
	tick_until_eval_pred(&scenario, "collector Run cancelled", 120, || async {
		aidash_server::database::test_root(async |outside| {
			scenario
				.runtime
				.store
				.run(outside, &TEST_FIXTURE, collector_run_id)
				.await
		})
		.await
		.unwrap()
		.phase() == RunPhase::Cancelled
	})
	.await;

	// Release p1 and s1.
	let p1_req = pending_human_request_matching(&scenario, "Hold p1 until collector is cancelled.")
		.await
		.unwrap();
	let s1_req = pending_human_request_matching(&scenario, "Hold s1 until collector is cancelled.")
		.await
		.unwrap();
	answer_human(&scenario, p1_req, "Run p1").await;
	answer_human(&scenario, s1_req, "Run s1").await;

	let card = tick_until_card(&scenario, "p1 judged and sibling s1 completed", 350, |c| {
		queue_summary(c, SIBLING_QUEUE)["completed"] == 1
			&& state.lock().unwrap().item_judge_calls.get("p1").copied() == Some(1)
	})
	.await;

	tick_until_eval_pred(&scenario, "other_collector processed s1", 200, || async {
		!seat_queue_notices_for_item(
			&scenario,
			"other_collector",
			SIBLING_QUEUE,
			"s1",
			"Sibling s1 output.",
		)
		.await
		.is_empty()
			&& state.lock().unwrap().other_collector_turn >= 1
	})
	.await;

	// Verify p1 completed independently but has 0 notices in collector or other_collector ledgers.
	let p1_item = item_record(&card, PAGES_QUEUE, "p1");
	let p1_task_id: Uuid = serde_json::from_value(p1_item["child_task_id"].clone()).unwrap();
	let p1_task = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.task(outside, &TEST_FIXTURE, p1_task_id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(p1_task.status, TaskStatus::Completed);
	assert!(item_completion_message_exists(&scenario, &p1_task, 1).await);

	assert!(
		seat_queue_notices_for_item(
			&scenario,
			"collector",
			PAGES_QUEUE,
			"p1",
			"Secret pages p1 result for collector only."
		)
		.await
		.is_empty()
	);
	assert!(
		seat_queue_notices_for_item(
			&scenario,
			"other_collector",
			PAGES_QUEUE,
			"p1",
			"Secret pages p1 result for collector only."
		)
		.await
		.is_empty(),
		"p1 must never replay to another seat (other_collector)"
	);
	let cond_prompts = state.lock().unwrap().conductor_prompts.clone();
	assert_undelivered_blockage_visible(&scenario, p1_item, "collector", &cond_prompts).await;

	// Even after evaluation passes and any topology update omitting collector, other_collector
	// must never receive p1.
	let hold = "Hold Conductor after missing-collector test.";
	tick_until_eval_pred(
		&scenario,
		"Conductor waiting before update",
		200,
		|| async {
			pending_human_request_matching(&scenario, hold)
				.await
				.is_some()
		},
	)
	.await;
	state.lock().unwrap().attempt_remove_collector = true;
	let cond_req = pending_human_request_matching(&scenario, hold)
		.await
		.unwrap();
	answer_human(&scenario, cond_req, "Try update").await;
	tick_until_eval_pred(
		&scenario,
		"Conductor received the pinned-recipient refusal",
		200,
		|| async {
			let run = aidash_server::database::test_root(async |outside| {
				scenario
					.runtime
					.store
					.run(outside, &TEST_FIXTURE, scenario.run)
					.await
			})
			.await
			.unwrap();
			root_tool_result(&run, "topology_apply").is_some_and(|outcome| {
				outcome
					.to_string()
					.contains("still needs its original recipient collector")
			})
		},
	)
	.await;
	assert!(state.lock().unwrap().removal_sent);
	assert_eq!(scenario.card().await["topology"]["revision"], 1);
	assert!(
		member_runs_for_seat(&scenario, "replacement")
			.await
			.is_empty()
	);
	for _ in 0..3 {
		Box::pin(work_queue_evaluation_pass(&scenario.runtime, Utc::now()))
			.await
			.unwrap();
		drain_worker(&scenario.runtime).await;
	}
	assert!(
		seat_queue_notices_for_item(
			&scenario,
			"other_collector",
			PAGES_QUEUE,
			"p1",
			"Secret pages p1 result for collector only."
		)
		.await
		.is_empty(),
		"p1 must never replay to other_collector after topology update or evaluation pass"
	);
	assert!(
		!aidash_server::database::test_root(async |outside| scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, scenario.run)
			.await)
		.await
		.unwrap()
		.phase()
		.is_terminal(),
		"Conductor must not falsely complete with missing collector delivery"
	);
}

// ===========================================================================
// #1607: Outside expert ending while holding open Work Queue item Asks
// ===========================================================================

#[derive(Default)]
struct OutsideExpertScenarioState {
	conductor_calls: u32,
	conductor_prompts: Vec<String>,
	item_judge_calls: BTreeMap<String, u32>,
	item_turns: BTreeMap<(String, String), usize>,
	seen_item_prompts: BTreeMap<(String, String), Vec<String>>,
	feeder_turn: usize,
	collector_turn: usize,
	expert_turn: usize,
	p1_req_id: Option<String>,
}

fn expert_wait_is_recorded(item: &Value, expert: &str) -> bool {
	let Some(id) = ask_request_id(item) else {
		return false;
	};
	item["status"] == "running"
		&& item["history"].as_array().is_some_and(|history| {
			history
				.iter()
				.filter(|e| {
					e["operation"] == "expert_ended" && e["to"] == expert && e["request_id"] == id
				})
				.count() == 1
		})
}

/// #1607:
/// Two items (`p1`, `p2`) ask the same external-to-item `expert`, alongside an unaffected
/// sibling (`p3_ok`). `expert` answers `p1` via `work_return(request_id)` and then completes
/// with a final message about `p1` without answering `p2`.
/// - `p1` completes once and delivers to `collector`.
/// - `p3_ok` completes after `expert` ends and delivers to `collector`.
/// - `p2` NEVER receives `expert`'s final message or `p1`'s reply, is never falsely completed
///   or force-judged, preserves its `ask` evidence, and is flagged/notified to the Conductor.
#[rstest::rstest]
#[tokio::test]
async fn outside_expert_answers_one_ask_and_ends_leaving_open_ask_blocked_without_synthesizing_reply(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let doc = consult_topology();
	let state = Arc::new(Mutex::new(OutsideExpertScenarioState::default()));
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;

	let known = ["feeder", "reader", "expert", "collector"]
		.map(String::from)
		.to_vec();
	let doc_clone = doc.clone();
	let router_state = state.clone();

	scenario.respond_with(move |body| {
		if let Some(reply) = summary_reply(body) {
			return Some(reply);
		}
		let tools = tool_names(body);
		let (messages_text, last_user_text) = extract_messages(body);
		let mut st = router_state.lock().unwrap();

		if tools.is_empty() && messages_text.contains("You judge whether a task") {
			if let Some(item_id) = judge_item_id(&last_user_text) {
				*st.item_judge_calls.entry(item_id).or_default() += 1;
			}
			return Some(say(MET_JSON));
		}

		if tools.iter().any(|name| name == "goal_propose") {
			st.conductor_calls += 1;
			st.conductor_prompts.push(messages_text);
			return match st.conductor_calls {
				1 => Some(call(
					"goal_propose",
					json!({"goal": "Consult expert for p1 and p2 while keeping p3_ok unaffected."}),
				)),
				2 => Some(call(
					"topology_apply",
					json!({"document": doc_clone.to_string()}),
				)),
				3 => Some(call(
					"work_handoff",
					json!({"instruction": "Process p1, p2, and p3_ok."}),
				)),
				_ => Some(call(
					"human_request",
					json!({"kind": "QUESTION", "prompt": "Hold Conductor after expert ends."}),
				)),
			};
		}

		let participant = participant_from_text(&messages_text, &known)?;
		match participant.as_str() {
			"feeder" => {
				st.feeder_turn += 1;
				match st.feeder_turn {
					1 => Some(call(
						"queue_enqueue",
						json!({
							"queue": PAGES_QUEUE,
							"wave": "expert-wave",
							"final": true,
							"items": [
								{"item_id": "p1", "instruction": "Ask expert about p1."},
								{"item_id": "p2", "instruction": "Ask expert about p2."},
								{"item_id": "p3_ok", "instruction": "Pass unaffected sibling p3_ok."}
							]
						}),
					)),
					_ => Some(say("Feeder finished.")),
				}
			}
			"reader" => {
				let item_id = item_id_from_text(&messages_text)?;
				let key = (participant, item_id.clone());
				let turn = {
					let entry = st.item_turns.entry(key.clone()).or_default();
					*entry += 1;
					*entry
				};
				st.seen_item_prompts
					.entry(key)
					.or_default()
					.push(messages_text);
				match (item_id.as_str(), turn) {
					("p1", 1) | ("p2", 1) => Some(call(
						"ask",
						json!({"thread": "consult", "to": "expert", "content": format!("Check {item_id}.")}),
					)),
					("p3_ok", 1) => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold p3_ok until expert finishes."}),
					)),
					_ => Some(call(
						"pass",
						json!({"content": format!("Final {item_id} output.")}),
					)),
				}
			}
			"collector" => {
				st.collector_turn += 1;
				Some(call(
					"work_return",
					json!({"content": format!("Collector turn {} handled.", st.collector_turn)}),
				))
			}
			"expert" => {
				st.expert_turn += 1;
				match st.expert_turn {
					1 => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold expert until both asks arrive."}),
					)),
					2 => {
						let req_1 = st.p1_req_id.clone().expect("p1_req_id recorded");
						Some(call(
							"work_return",
							json!({"request_id": req_1, "content": "Expert reply for p1."}),
						))
					}
					// Complete (and repeat if reminded) with a final message about p1 without answering p2.
					_ => Some(say("Finished reviewing p1.")),
				}
			}
			_ => None,
		}
	});

	// Arrange: wait until p1 and p2 asks are both open and present in expert's run_inputs ledger.
	let parked_card = tick_until_card(&scenario, "p1 and p2 asks reached expert", 350, |c| {
		let p1 = item_record(c, PAGES_QUEUE, "p1");
		let p2 = item_record(c, PAGES_QUEUE, "p2");
		ask_request_id(p1).is_some() && ask_request_id(p2).is_some()
	})
	.await;
	let p1_req = ask_request_id(item_record(&parked_card, PAGES_QUEUE, "p1")).unwrap();
	let p2_req = ask_request_id(item_record(&parked_card, PAGES_QUEUE, "p2")).unwrap();
	assert_ne!(p1_req, p2_req);
	{
		let mut st = state.lock().unwrap();
		st.p1_req_id = Some(p1_req.clone());
	}
	tick_until_eval_pred(
		&scenario,
		"both Ask notices recorded in expert input ledger and p3_ok parked",
		200,
		|| async {
			let runs = member_runs_for_seat(&scenario, "expert").await;
			if runs.is_empty() {
				return false;
			}
			let inputs = test_root(async |outside| {
				scenario
					.runtime
					.store
					.run_inputs(outside, &TEST_FIXTURE, runs[0].1.id)
					.await
			})
			.await
			.unwrap();
			let has_1 = inputs.iter().any(|i| i.content.contains(&p1_req));
			let has_2 = inputs.iter().any(|i| i.content.contains(&p2_req));
			has_1
				&& has_2 && pending_human_request_matching(
				&scenario,
				"Hold expert until both asks arrive.",
			)
			.await
			.is_some() && pending_human_request_matching(
				&scenario,
				"Hold p3_ok until expert finishes.",
			)
			.await
			.is_some()
		},
	)
	.await;

	let expert_run_id = member_runs_for_seat(&scenario, "expert").await[0].1.id;
	let structured_sql = Query::select()
		.column(Alias::new("ask_delivery"))
		.from(Alias::new("run_inputs"))
		.and_where(Expr::col("run_id").eq(Expr::value(expert_run_id)))
		.and_where(Expr::col("ask_delivery").is_not_null())
		.to_string(PostgresQueryBuilder);
	let structured_records: Vec<Value> = query_scalar(&structured_sql)
		.scalar_all(scenario.runtime.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	assert_eq!(
		structured_records.len(),
		2,
		"always-on keyed Asks must populate ask_delivery for both asks: {structured_records:?}"
	);

	// Act: let expert answer p1 and then finish without answering p2.
	wait_and_answer_human(
		&scenario,
		"Hold expert until both asks arrive.",
		"Answer p1 only",
	)
	.await;

	// Assert #1607: expert reaches terminal AND p2 is flagged/failed AND Conductor is notified.
	tick_until_eval_pred(
		&scenario,
		"expert ended and open p2 request flagged to Conductor",
		350,
		|| async {
			let expert_done = aidash_server::database::test_root(async |outside| {
				scenario
					.runtime
					.store
					.run(outside, &TEST_FIXTURE, expert_run_id)
					.await
			})
			.await
			.unwrap()
			.phase()
			.is_terminal();
			let card = scenario.card().await;
			let p1_done = item_record(&card, PAGES_QUEUE, "p1")["status"] == "completed";
			let p2_flagged =
				expert_wait_is_recorded(item_record(&card, PAGES_QUEUE, "p2"), "expert");
			let prompts = state.lock().unwrap().conductor_prompts.clone();
			let cond_saw = conductor_received(
				&scenario,
				&prompts,
				&["work_queue_expert_ended", &p2_req, "p2"],
			)
			.await;
			expert_done && p1_done && p2_flagged && cond_saw
		},
	)
	.await;

	// Release unaffected sibling p3_ok AFTER expert ended; it must complete and deliver to collector.
	wait_and_answer_human(
		&scenario,
		"Hold p3_ok until expert finishes.",
		"Finish sibling p3_ok",
	)
	.await;
	let final_card = tick_until_card(&scenario, "p3_ok completed after expert ended", 250, |c| {
		item_record(c, PAGES_QUEUE, "p3_ok")["status"] == "completed"
	})
	.await;
	tick_until_eval_pred(
		&scenario,
		"collector received p1 and p3_ok",
		200,
		|| async {
			!seat_queue_notices_for_item(
				&scenario,
				"collector",
				PAGES_QUEUE,
				"p1",
				"Final p1 output.",
			)
			.await
			.is_empty() && !seat_queue_notices_for_item(
				&scenario,
				"collector",
				PAGES_QUEUE,
				"p3_ok",
				"Final p3_ok output.",
			)
			.await
			.is_empty()
		},
	)
	.await;

	// Assert: p2 was never synthesized, never judged, never delivered, and preserves its Ask evidence.
	let p2_item = item_record(&final_card, PAGES_QUEUE, "p2");
	assert_ne!(p2_item["status"], "completed", "{p2_item}");
	assert_eq!(ask_request_id(p2_item).as_deref(), Some(p2_req.as_str()));
	assert!(
		seat_queue_notices_for_item(
			&scenario,
			"collector",
			PAGES_QUEUE,
			"p2",
			"Final p2 output."
		)
		.await
		.is_empty(),
		"collector must never receive p2"
	);
	let guard = state.lock().unwrap();
	assert_eq!(guard.item_judge_calls.get("p1").copied(), Some(1));
	assert_eq!(guard.item_judge_calls.get("p3_ok").copied(), Some(1));
	assert_eq!(
		guard.item_judge_calls.get("p2").copied().unwrap_or(0),
		0,
		"open request bound to terminal expert must never be force-judged"
	);
	let p2_prompts = &guard.seen_item_prompts[&("reader".into(), "p2".into())];
	assert_eq!(
		p2_prompts.len(),
		1,
		"p2 reader must never be woken with a synthesized reply: {p2_prompts:?}"
	);
	assert!(
		!p2_prompts[0].contains("Finished reviewing p1.")
			&& !p2_prompts[0].contains("Expert reply for p1.")
	);
	drop(guard);
	assert_no_redelivery_refusal(&scenario, &["p1", "p2"]).await;
}

/// #1607:
/// Multiple unanswered item Asks (`p1`, `p2`) remain open when outside `expert` finishes
/// without answering any request, alongside unaffected sibling `p3_ok`.
/// Both open requests are flagged separately, survive a fresh `Federation` restart without
/// synthesizing replies or duplicate answers, and keep `p3_ok` intact.
#[rstest::rstest]
#[tokio::test]
async fn outside_expert_multiple_unanswered_asks_flagged_separately_across_restart(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let doc = consult_topology();
	let state = Arc::new(Mutex::new(OutsideExpertScenarioState::default()));
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;

	let known = ["feeder", "reader", "expert", "collector"]
		.map(String::from)
		.to_vec();
	let doc_clone = doc.clone();
	let router_state = state.clone();

	scenario.respond_with(move |body| {
		if let Some(reply) = summary_reply(body) {
			return Some(reply);
		}
		let tools = tool_names(body);
		let (messages_text, last_user_text) = extract_messages(body);
		let mut st = router_state.lock().unwrap();

		if tools.is_empty() && messages_text.contains("You judge whether a task") {
			if let Some(item_id) = judge_item_id(&last_user_text) {
				*st.item_judge_calls.entry(item_id).or_default() += 1;
			}
			return Some(say(MET_JSON));
		}

		if tools.iter().any(|name| name == "goal_propose") {
			st.conductor_calls += 1;
			st.conductor_prompts.push(messages_text);
			return match st.conductor_calls {
				1 => Some(call(
					"goal_propose",
					json!({"goal": "Flag multiple unanswered asks separately across restart."}),
				)),
				2 => Some(call(
					"topology_apply",
					json!({"document": doc_clone.to_string()}),
				)),
				3 => Some(call(
					"work_handoff",
					json!({"instruction": "Process p1, p2, and p3_ok."}),
				)),
				_ => Some(call(
					"human_request",
					json!({"kind": "QUESTION", "prompt": "Hold Conductor after unanswered expert exit."}),
				)),
			};
		}

		let participant = participant_from_text(&messages_text, &known)?;
		match participant.as_str() {
			"feeder" => {
				st.feeder_turn += 1;
				match st.feeder_turn {
					1 => Some(call(
						"queue_enqueue",
						json!({
							"queue": PAGES_QUEUE,
							"wave": "unanswered-wave",
							"final": true,
							"items": [
								{"item_id": "p1", "instruction": "Ask expert about p1."},
								{"item_id": "p2", "instruction": "Ask expert about p2."},
								{"item_id": "p3_ok", "instruction": "Pass unaffected p3_ok."}
							]
						}),
					)),
					_ => Some(say("Feeder finished.")),
				}
			}
			"reader" => {
				let item_id = item_id_from_text(&messages_text)?;
				let key = (participant, item_id.clone());
				let turn = {
					let entry = st.item_turns.entry(key.clone()).or_default();
					*entry += 1;
					*entry
				};
				st.seen_item_prompts
					.entry(key)
					.or_default()
					.push(messages_text);
				match (item_id.as_str(), turn) {
					("p1", 1) | ("p2", 1) => Some(call(
						"ask",
						json!({"thread": "consult", "to": "expert", "content": format!("Check {item_id}.")}),
					)),
					("p3_ok", 1) => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold p3_ok until expert ends."}),
					)),
					_ => Some(call(
						"pass",
						json!({"content": format!("Final {item_id} output.")}),
					)),
				}
			}
			"collector" => {
				st.collector_turn += 1;
				Some(call(
					"work_return",
					json!({"content": "Collected unaffected p3_ok."}),
				))
			}
			"expert" => {
				st.expert_turn += 1;
				match st.expert_turn {
					1 => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold expert until both asks arrive."}),
					)),
					// Finish without answering either p1 or p2 (repeat if reminded).
					_ => Some(say("Closing without answering any request.")),
				}
			}
			_ => None,
		}
	});

	let parked_card = tick_until_card(&scenario, "p1 and p2 asks open", 350, |c| {
		let p1 = item_record(c, PAGES_QUEUE, "p1");
		let p2 = item_record(c, PAGES_QUEUE, "p2");
		ask_request_id(p1).is_some() && ask_request_id(p2).is_some()
	})
	.await;
	let req_1 = ask_request_id(item_record(&parked_card, PAGES_QUEUE, "p1")).unwrap();
	let req_2 = ask_request_id(item_record(&parked_card, PAGES_QUEUE, "p2")).unwrap();
	assert_ne!(req_1, req_2);

	tick_until_eval_pred(
		&scenario,
		"both asks in expert ledger and holds ready",
		200,
		|| async {
			let runs = member_runs_for_seat(&scenario, "expert").await;
			if runs.is_empty() {
				return false;
			}
			let inputs = test_root(async |outside| {
				scenario
					.runtime
					.store
					.run_inputs(outside, &TEST_FIXTURE, runs[0].1.id)
					.await
			})
			.await
			.unwrap();
			inputs.iter().any(|i| i.content.contains(&req_1))
				&& inputs.iter().any(|i| i.content.contains(&req_2))
				&& pending_human_request_matching(&scenario, "Hold expert until both asks arrive.")
					.await
					.is_some() && pending_human_request_matching(&scenario, "Hold p3_ok until expert ends.")
				.await
				.is_some()
		},
	)
	.await;
	let expert_run_id = member_runs_for_seat(&scenario, "expert").await[0].1.id;
	let sql = Query::select()
		.column(Alias::new("ask_delivery"))
		.from(Alias::new("run_inputs"))
		.and_where(Expr::col("run_id").eq(Expr::value(expert_run_id)))
		.and_where(Expr::col("message_id").is_not_null())
		.and_where(Expr::col("ask_delivery").is_not_null())
		.to_string(PostgresQueryBuilder);
	let records: Vec<Value> = query_scalar(&sql)
		.scalar_all(scenario.runtime.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	for (item, request) in [("p1", &req_1), ("p2", &req_2)] {
		assert_eq!(
			records
				.iter()
				.filter(|r| r["item"] == item
					&& r["request_id"] == request.as_str()
					&& r["participant"] == "expert"
					&& r["delivery_kind"] == "Initial"
					&& r["source"].is_string()
					&& r["task"].is_string())
				.count(),
			1,
			"always-on keyed Asks must write structured delivery records"
		);
	}

	wait_and_answer_human(
		&scenario,
		"Hold expert until both asks arrive.",
		"Close without answering",
	)
	.await;

	tick_until_eval_pred(
		&scenario,
		"expert terminal and both unanswered asks flagged to Conductor",
		350,
		|| async {
			let expert_done = aidash_server::database::test_root(async |outside| {
				scenario
					.runtime
					.store
					.run(outside, &TEST_FIXTURE, expert_run_id)
					.await
			})
			.await
			.unwrap()
			.phase()
			.is_terminal();
			let card = scenario.card().await;
			let p1_flagged =
				expert_wait_is_recorded(item_record(&card, PAGES_QUEUE, "p1"), "expert");
			let p2_flagged =
				expert_wait_is_recorded(item_record(&card, PAGES_QUEUE, "p2"), "expert");
			let prompts = state.lock().unwrap().conductor_prompts.clone();
			let cond_saw = conductor_received(
				&scenario,
				&prompts,
				&["work_queue_expert_ended", &req_1, "p1"],
			)
			.await && conductor_received(
				&scenario,
				&prompts,
				&["work_queue_expert_ended", &req_2, "p2"],
			)
			.await;
			expert_done && p1_flagged && p2_flagged && cond_saw
		},
	)
	.await;

	wait_and_answer_human(&scenario, "Hold p3_ok until expert ends.", "Proceed").await;
	tick_until_card(&scenario, "p3_ok completed", 250, |c| {
		item_record(c, PAGES_QUEUE, "p3_ok")["status"] == "completed"
	})
	.await;

	// Simulate server restart and repeated evaluation passes; verify durable preservation & idempotency.
	let restarted = Federation::inject(&fixture.application.context)
		.await
		.unwrap();
	for _ in 0..3 {
		Box::pin(work_queue_evaluation_pass(&restarted, Utc::now()))
			.await
			.unwrap();
		drain_worker(&restarted).await;
	}

	let after_restart_card = scenario.card().await;
	for (item_id, req_id) in [("p1", &req_1), ("p2", &req_2)] {
		let rec = item_record(&after_restart_card, PAGES_QUEUE, item_id);
		assert_ne!(rec["status"], "completed", "{rec}");
		assert_eq!(ask_request_id(rec).as_deref(), Some(req_id.as_str()));
		assert!(
			expert_wait_is_recorded(rec, "expert"),
			"open request {req_id} on {item_id} must stay flagged across restart: {rec}"
		);
		assert!(
			seat_queue_notices_for_item(
				&scenario,
				"collector",
				PAGES_QUEUE,
				item_id,
				&format!("Final {item_id} output.")
			)
			.await
			.is_empty()
		);
	}
	assert_eq!(
		seat_queue_notices_for_item(
			&scenario,
			"collector",
			PAGES_QUEUE,
			"p3_ok",
			"Final p3_ok output."
		)
		.await
		.len(),
		1,
		"p3_ok must deliver exactly once across restart"
	);
	let guard = state.lock().unwrap();
	assert_eq!(guard.item_judge_calls.get("p1").copied().unwrap_or(0), 0);
	assert_eq!(guard.item_judge_calls.get("p2").copied().unwrap_or(0), 0);
	assert_eq!(guard.item_judge_calls.get("p3_ok").copied(), Some(1));
	for item_id in ["p1", "p2"] {
		assert_eq!(
			guard.seen_item_prompts[&("reader".into(), item_id.into())].len(),
			1,
			"{item_id} must never receive a synthesized reply"
		);
	}
	drop(guard);
	assert_no_redelivery_refusal(&scenario, &["p1", "p2"]).await;
}

/// #1607:
/// Outside `expert` answers `p1` (so `p1` completes and delivers to `collector`), then
/// holds open request `p2` while dying via live worker lease recovery (`RunPhase::Failed`).
/// - `p1` is never re-judged or re-delivered.
/// - `p2` is flagged/failed to Conductor without synthesized reply or forced judgment.
/// - Unaffected sibling `p3_ok` completes and delivers to `collector`.
#[rstest::rstest]
#[tokio::test]
async fn outside_expert_terminal_after_live_lease_recovery_flags_open_ask_without_rejudging_delivered_item(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let doc = consult_topology();
	let state = Arc::new(Mutex::new(OutsideExpertScenarioState::default()));
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;

	let known = ["feeder", "reader", "expert", "collector"]
		.map(String::from)
		.to_vec();
	let doc_clone = doc.clone();
	let router_state = state.clone();

	scenario.respond_with(move |body| {
		if let Some(reply) = summary_reply(body) {
			return Some(reply);
		}
		let tools = tool_names(body);
		let (messages_text, last_user_text) = extract_messages(body);
		let mut st = router_state.lock().unwrap();

		if tools.is_empty() && messages_text.contains("You judge whether a task") {
			if let Some(item_id) = judge_item_id(&last_user_text) {
				*st.item_judge_calls.entry(item_id).or_default() += 1;
			}
			return Some(say(MET_JSON));
		}

		if tools.iter().any(|name| name == "goal_propose") {
			st.conductor_calls += 1;
			st.conductor_prompts.push(messages_text);
			return match st.conductor_calls {
				1 => Some(call(
					"goal_propose",
					json!({"goal": "Detect terminal expert after live lease recovery."}),
				)),
				2 => Some(call(
					"topology_apply",
					json!({"document": doc_clone.to_string()}),
				)),
				3 => Some(call(
					"work_handoff",
					json!({"instruction": "Process p1, p2, and p3_ok."}),
				)),
				_ => Some(call(
					"human_request",
					json!({"kind": "QUESTION", "prompt": "Hold Conductor after expert lease failure."}),
				)),
			};
		}

		let participant = participant_from_text(&messages_text, &known)?;
		match participant.as_str() {
			"feeder" => {
				st.feeder_turn += 1;
				match st.feeder_turn {
					1 => Some(call(
						"queue_enqueue",
						json!({
							"queue": PAGES_QUEUE,
							"wave": "lease-expert-wave",
							"final": true,
							"items": [
								{"item_id": "p1", "instruction": "Ask expert about p1."},
								{"item_id": "p2", "instruction": "Ask expert about p2."},
								{"item_id": "p3_ok", "instruction": "Pass unaffected sibling p3_ok."}
							]
						}),
					)),
					_ => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold feeder after enqueue."}),
					)),
				}
			}
			"reader" => {
				let item_id = item_id_from_text(&messages_text)?;
				let key = (participant, item_id.clone());
				let turn = {
					let entry = st.item_turns.entry(key.clone()).or_default();
					*entry += 1;
					*entry
				};
				st.seen_item_prompts
					.entry(key)
					.or_default()
					.push(messages_text);
				match (item_id.as_str(), turn) {
					("p1", 1) | ("p2", 1) => Some(call(
						"ask",
						json!({"thread": "consult", "to": "expert", "content": format!("Check {item_id}.")}),
					)),
					("p3_ok", 1) => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold p3_ok until expert crashes."}),
					)),
					_ => Some(call(
						"pass",
						json!({"content": format!("Final {item_id} output.")}),
					)),
				}
			}
			"collector" => {
				st.collector_turn += 1;
				Some(call(
					"work_return",
					json!({"content": format!("Collected item {}.", st.collector_turn)}),
				))
			}
			"expert" => {
				st.expert_turn += 1;
				match st.expert_turn {
					1 => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold expert until both asks arrive."}),
					)),
					2 => {
						let req_1 = st.p1_req_id.clone().expect("p1_req_id recorded");
						Some(call(
							"work_return",
							json!({"request_id": req_1, "content": "Expert reply for p1."}),
						))
					}
					_ => Some(call(
						"human_request",
						json!({"kind": "QUESTION", "prompt": "Hold expert before live lease crash."}),
					)),
				}
			}
			_ => None,
		}
	});

	let parked_card = tick_until_card(&scenario, "p1 and p2 asks open", 350, |c| {
		let p1 = item_record(c, PAGES_QUEUE, "p1");
		let p2 = item_record(c, PAGES_QUEUE, "p2");
		ask_request_id(p1).is_some() && ask_request_id(p2).is_some()
	})
	.await;
	let req_1 = ask_request_id(item_record(&parked_card, PAGES_QUEUE, "p1")).unwrap();
	let req_2 = ask_request_id(item_record(&parked_card, PAGES_QUEUE, "p2")).unwrap();
	{
		let mut st = state.lock().unwrap();
		st.p1_req_id = Some(req_1);
	}

	wait_and_answer_human(
		&scenario,
		"Hold expert until both asks arrive.",
		"Answer p1 first",
	)
	.await;

	// Let p1 finish completely and deliver to collector, while expert parks before lease crash.
	tick_until_eval_pred(
		&scenario,
		"p1 delivered to collector and expert parked before lease crash",
		350,
		|| async {
			let delivered_p1 = !seat_queue_notices_for_item(
				&scenario,
				"collector",
				PAGES_QUEUE,
				"p1",
				"Final p1 output.",
			)
			.await
			.is_empty();
			let expert_ready =
				pending_human_request_matching(&scenario, "Hold expert before live lease crash.")
					.await
					.is_some();
			let p3_parked =
				pending_human_request_matching(&scenario, "Hold p3_ok until expert crashes.")
					.await
					.is_some();
			delivered_p1 && expert_ready && p3_parked && state.lock().unwrap().collector_turn >= 1
		},
	)
	.await;
	drain_worker(&scenario.runtime).await;

	let expert_run_id = member_runs_for_seat(&scenario, "expert").await[0].1.id;
	let crash_hold =
		pending_human_request_matching(&scenario, "Hold expert before live lease crash.")
			.await
			.unwrap();
	answer_human(&scenario, crash_hold, "Wake for crash").await;
	exhaust_run_lease_recovery(&scenario, expert_run_id).await;
	let failed_expert = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, expert_run_id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(failed_expert.phase(), RunPhase::Failed);

	// Evaluator + worker must detect the failed expert and flag p2 to Conductor.
	tick_until_eval_pred(
		&scenario,
		"terminal expert after lease recovery flagged p2 to Conductor",
		300,
		|| async {
			let card = scenario.card().await;
			let p2_flagged =
				expert_wait_is_recorded(item_record(&card, PAGES_QUEUE, "p2"), "expert");
			let prompts = state.lock().unwrap().conductor_prompts.clone();
			let cond_saw = conductor_received(
				&scenario,
				&prompts,
				&["work_queue_expert_ended", &req_2, "p2"],
			)
			.await;
			p2_flagged && cond_saw
		},
	)
	.await;

	// Release unaffected sibling p3_ok.
	wait_and_answer_human(
		&scenario,
		"Hold p3_ok until expert crashes.",
		"Finish sibling",
	)
	.await;
	let final_card = tick_until_card(&scenario, "p3_ok completed", 250, |c| {
		item_record(c, PAGES_QUEUE, "p3_ok")["status"] == "completed"
	})
	.await;
	tick_until_eval_pred(&scenario, "collector received p3_ok", 200, || async {
		!seat_queue_notices_for_item(
			&scenario,
			"collector",
			PAGES_QUEUE,
			"p3_ok",
			"Final p3_ok output.",
		)
		.await
		.is_empty()
	})
	.await;

	// Assert p1 was never rejudged or re-delivered, p2 was never synthesized/judged/delivered,
	// and p2's Ask evidence remains intact.
	let p2_item = item_record(&final_card, PAGES_QUEUE, "p2");
	assert_ne!(p2_item["status"], "completed", "{p2_item}");
	assert_eq!(ask_request_id(p2_item).as_deref(), Some(req_2.as_str()));
	assert_eq!(
		seat_queue_notices_for_item(
			&scenario,
			"collector",
			PAGES_QUEUE,
			"p1",
			"Final p1 output."
		)
		.await
		.len(),
		1,
		"delivered p1 must not be re-delivered"
	);
	assert!(
		seat_queue_notices_for_item(
			&scenario,
			"collector",
			PAGES_QUEUE,
			"p2",
			"Final p2 output."
		)
		.await
		.is_empty()
	);
	let guard = state.lock().unwrap();
	assert_eq!(
		guard.item_judge_calls.get("p1").copied(),
		Some(1),
		"delivered p1 must not be re-judged"
	);
	assert_eq!(guard.item_judge_calls.get("p3_ok").copied(), Some(1));
	assert_eq!(guard.item_judge_calls.get("p2").copied().unwrap_or(0), 0);
	assert_eq!(
		guard.seen_item_prompts[&("reader".into(), "p2".into())].len(),
		1
	);
}
