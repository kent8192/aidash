//! #1439 E2E: Work Queue concurrency and dispatch (ADR 0193, #1403).
//!
//! Every test drives the real worker, a scripted provider and the HTTP Card
//! API. Item requests are answered by content (`respond_with`), because
//! concurrent items reach the provider in no fixed order. The server's 5 s
//! evaluation loop is run on demand through the `testing` seam, and the 30 s /
//! 60 s windows use an explicit evaluation time.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use super::*;
use aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass;
use aidash_server::database::test_root;
use common::native_application as fixture;
use reinhardt::query::{Alias, Expr, Query};
use std::collections::BTreeMap;

#[path = "scaling/expansion.rs"]
mod expansion;

#[path = "scaling/pilot.rs"]
mod pilot;

#[path = "scaling/publication.rs"]
mod publication;

const QUEUE: &str = "big";
const MET: &str = r#"{"verdict":"met","reason":"The item is processed."}"#;
const IMPOSSIBLE: &str = r#"{"verdict":"impossible","reason":"The item cannot be done."}"#;

/// A Topology with one Work Queue of `items` declared items `i01`, `i02`, ...
fn queue_document(items: usize) -> Value {
	let list: Vec<Value> = (1..=items)
		.map(|n| json!({"item_id": format!("i{n:02}"), "instruction": format!("Process item {n}")}))
		.collect();
	json!({
		"participants": [
			{"id": "worker", "agent": "research@1.0.0", "why": "Processes one item"},
			{"id":"boundary","agent":"research@1.0.0","why":"The independent queue can also be fed by the surrounding team."}
		],
		"threads": [
			{"id":"queue-exit","participants":["worker","boundary"],"writers":["worker","boundary"],"ask":[],"pass":[["worker","boundary"]],"why":"Queue exit to the surrounding team."},
			{"id":"queue-entry","participants":["worker","boundary"],"writers":["worker","boundary"],"ask":[],"pass":[["boundary","worker"]],"back":[{"pair":["boundary","worker"],"rounds":1}],"why":"Queue input from the surrounding team."}
		],
		"load_balancing": [{
			"queue": QUEUE,
			"members":["worker"],
			"source": {"items": list},
			"completion_criteria": "The item is processed",
			"why": "Scale items by provider responses"
		}],
		"entry_points": ["worker"],
		"exit_points": ["boundary"],
		"why_entry_exit": "The worker processes each item and the boundary returns its result."
	})
}

/// What the scripted provider answers per item; anything not scripted gets a
/// plain answer and a `met` verdict.
#[derive(Default)]
struct Plan {
	work: BTreeMap<String, VecDeque<Value>>,
	judge: BTreeMap<String, VecDeque<Value>>,
	/// Working-model requests the provider received per item, failures included.
	work_calls: BTreeMap<String, u32>,
	/// The Conductor's scripted turns. Once they are used up it keeps waiting:
	/// its Goal is never met, so a woken Conductor does not close the Card.
	conductor: VecDeque<Value>,
}
type Shared = Arc<Mutex<Plan>>;

fn item_of(text: &str) -> Option<String> {
	let start = text.find("Item ID: ")? + "Item ID: ".len();
	Some(
		text[start..]
			.chars()
			.take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
			.collect(),
	)
}

fn serve(plan: Shared) -> impl FnMut(&Value) -> Option<Value> + Send + 'static {
	let mut collected = 0;
	move |body| {
		// Reads the harness requires must not use up a scripted Conductor turn.
		if let Some(reply) =
			required_read(body).or_else(|| catch_up_reply(body, "Waiting for the items."))
		{
			return Some(reply);
		}
		let text = body.to_string();
		// The queue's outgoing Pass wakes a separate Participant. Its notice
		// quotes the Item ID but this is not another item model response.
		if body["tools"].as_array().is_some_and(|tools| {
			tools
				.iter()
				.any(|tool| tool["function"]["name"] == "work_return")
		}) {
			if text.contains("team_settled") {
				return Some(say("Finished collecting results."));
			}
			collected += 1;
			return Some(call(
				"work_return",
				json!({"content":format!("Collected result {collected}.")}),
			));
		}
		let mut plan = plan.lock().unwrap();
		let item = item_of(&text).filter(|_| !text.contains("goal_propose"));
		let Some(item) = item else {
			if let Some(turn) = plan.conductor.pop_front() {
				return Some(turn);
			}
			return Some(if text.contains("You judge whether a task") {
				say(
					r#"{"verdict":"not_yet","reason":"The items are still running.","unmet_criterion":"Every item has a result","correction":"Wait for the items"}"#,
				)
			} else {
				say("Waiting for the items.")
			});
		};
		if text.contains("You judge whether a task") {
			let scripted = plan.judge.get_mut(&item).and_then(VecDeque::pop_front);
			return Some(scripted.unwrap_or_else(|| say(MET)));
		}
		*plan.work_calls.entry(item.clone()).or_default() += 1;
		let scripted = plan.work.get_mut(&item).and_then(VecDeque::pop_front);
		Some(scripted.unwrap_or_else(|| say(&format!("Done {item}."))))
	}
}

/// Open a Scenario whose Conductor applies a queue of `items`, hands off, and
/// waits. `limit` is the person's ceiling, stored before the document applies.
/// No item Run has been ticked on return: every dispatched item is in flight.
async fn open_queue(
	fixture: &common::ApplicationFixture,
	items: usize,
	limit: Option<u32>,
) -> (Scenario, Shared) {
	open_queue_with(fixture, queue_document(items), limit, Plan::default()).await
}

async fn open_queue_with(
	fixture: &common::ApplicationFixture,
	doc: Value,
	limit: Option<u32>,
	plan: Plan,
) -> (Scenario, Shared) {
	open_queue_pinned(fixture, doc, limit, plan, None).await
}

/// `open_queue_with`, with the Conductor pinned at `conductor` when given.
async fn open_queue_pinned(
	fixture: &common::ApplicationFixture,
	doc: Value,
	limit: Option<u32>,
	plan: Plan,
	conductor: Option<&str>,
) -> (Scenario, Shared) {
	let (scenario, plan) = open_gated_queue(fixture, doc, limit, plan, conductor).await;
	if !queue(&scenario).await["pilot"].is_null() {
		pass_pilot(&scenario).await;
		work_queue_evaluation_pass(&scenario.runtime, Utc::now())
			.await
			.unwrap();
	}
	(scenario, plan)
}

/// These tests are about the items after the pilot. A queue with ten items or
/// fewer has none, and then this changes nothing.
async fn pass_pilot(s: &Scenario) {
	aidash_server::authorization::services::execution::testing::raise_pilot_threshold_for_test(
		&s.runtime, s.thread, QUEUE,
	)
	.await
	.unwrap();
}

/// `open_queue_pinned`, with the Pilot Gate that production starts.
async fn open_gated_queue(
	fixture: &common::ApplicationFixture,
	doc: Value,
	limit: Option<u32>,
	plan: Plan,
	conductor: Option<&str>,
) -> (Scenario, Shared) {
	let mut plan = plan;
	plan.conductor = VecDeque::from([
		call("goal_propose", json!({"goal": "Process every item."})),
		call("topology_apply", json!({"document": doc.to_string()})),
		call("work_handoff", json!({"instruction": "Process the item."})),
	]);
	let scenario = Scenario::open(fixture, false, Vec::new()).await;
	let plan: Shared = Arc::new(Mutex::new(plan));
	scenario.respond_with(serve(plan.clone()));
	if let Some(limit) = limit {
		exec(
			&scenario,
			&format!(
				"INSERT INTO thread_queue_limits (tenant, thread_id, queue, max_concurrency, why_limit, revision, updated_by, updated_at)
				 VALUES ('acme', '{}', '{QUEUE}', {limit}, 'Protect the renderer quota', 1, 'alice', now())",
				scenario.thread
			),
		)
		.await;
	}
	if let Some(version) = conductor {
		scenario.pin_conductor(version).await;
	}
	scenario.advance_until(|run| run.recovery.team_wait).await;
	(scenario, plan)
}

// ---- database access -------------------------------------------------------

async fn exec(s: &Scenario, sql: &str) {
	let mut tx = begin_fixture_deployment(s.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query(sql).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
}

/// Each Run's lease owner and lease clock, read in one snapshot: the clock
/// lives apart from the Run (#1847), and a release clears both at once.
async fn lease_clocks(
	s: &Scenario,
) -> BTreeMap<Uuid, (Option<Uuid>, Option<chrono::DateTime<Utc>>)> {
	sqlx::query_as::<_, (Uuid, Option<Uuid>, Option<chrono::DateTime<Utc>>)>(
		"SELECT r.id, r.lease_owner, l.until FROM task_executions r LEFT JOIN run_leases l ON l.run_id = r.id",
	)
		.fetch_all(s.runtime.store.pool.fixture_driver())
		.await
		.unwrap()
		.into_iter()
		.map(|(id, owner, until)| (id, (owner, until)))
		.collect()
}

async fn pod_capacity_wait(s: &Scenario, task: Uuid, kind: &str) {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let marker = Query::insert()
		.into_table(Alias::new("execution_task_capacity_waits"))
		.columns(["task_id", "tenant", "since", "reason", "kind"].map(Alias::new))
		.values_panic([
			Expr::value(task),
			Expr::value("acme"),
			Expr::value(chrono::Utc::now()),
			Expr::value("Waiting for Pod capacity."),
			Expr::value(kind),
		])
		.to_string(PostgresQueryBuilder);
	exec(s, &marker).await;
}

async fn count(s: &Scenario, sql: &str) -> i64 {
	let mut tx = begin_fixture_deployment(s.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let count = sqlx::query_scalar(sql).fetch_one(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	count
}

async fn text(s: &Scenario, sql: &str) -> Option<String> {
	let mut tx = begin_fixture_deployment(s.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let found = sqlx::query_scalar(sql)
		.fetch_optional(&mut *tx)
		.await
		.unwrap()
		.flatten();
	tx.commit().await.unwrap();
	found
}

async fn folded_queue(s: &Scenario) -> aidash_domain::topology::journal::Queue {
	let raw = text(s, &format!("SELECT jsonb_agg(event ORDER BY sequence)::text FROM subnode_journal_events WHERE subnode = '{}'", s.thread)).await.unwrap();
	let events: Vec<aidash_domain::topology::journal::Event> = serde_json::from_str(&raw).unwrap();
	aidash_domain::topology::journal::fold(&events)
		.unwrap()
		.queues
		.remove(QUEUE)
		.unwrap()
}

async fn scaler(s: &Scenario) -> Value {
	json!(folded_queue(s).await.state.scaler)
}
/// Accepted model responses of every Work Queue item Task tree, throttles excluded.
async fn responses(s: &Scenario) -> i64 {
	count(
		s,
		"SELECT count(*) FROM inference_attempts a
		 JOIN task_executions r ON r.id = a.run_id AND r.tenant = a.tenant
		 JOIN tasks t ON t.id = r.task_id AND t.tenant = r.tenant
		 WHERE t.work_queue_item_task_id IS NOT NULL
		   AND a.outcome = 'accepted' AND a.throttle_status IS NULL",
	)
	.await
}

async fn throttle_rows(s: &Scenario) -> i64 {
	count(
		s,
		"SELECT count(*) FROM inference_attempts WHERE throttle_status IS NOT NULL",
	)
	.await
}

// ---- driving ---------------------------------------------------------------

fn worker(s: &Scenario) -> Harness {
	Harness {
		federation: s.runtime.clone(),
	}
}

/// One evaluation pass as the server loop runs it, with no scheduling delay.
/// The test drives one worker step at a time, so the Runs it is not stepping
/// would look due for over 10 s without a worker (#1403 decision 8). Their
/// `updated_at` is refreshed first; `evaluate_without_refresh` leaves it alone.
async fn evaluate(s: &Scenario) {
	evaluate_at(s, Utc::now()).await;
}

async fn evaluate_at(s: &Scenario, now: chrono::DateTime<Utc>) {
	refresh_due_runs(s, now).await;
	work_queue_evaluation_pass(&s.runtime, now).await.unwrap();
}

async fn refresh_due_runs(s: &Scenario, now: chrono::DateTime<Utc>) {
	let mut tx = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::All],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(Alias::new("updated_at"), Expr::value(now))
				.and_where(Expr::col("phase").is_in(["READY", "THINKING", "TOOL_CALL"]))
				.and_where(
					Expr::col("task_id").in_subquery(
						Query::select()
							.column("id")
							.from("tasks")
							.and_where(Expr::col("work_queue_item_task_id").is_not_null())
							.to_owned(),
					),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn evaluate_without_refresh(s: &Scenario) {
	work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
}

async fn quiet_minute(s: &Scenario) {
	let start = Utc::now();
	for tick in 1..=13 {
		evaluate_at(s, start + Span::seconds(tick * 5)).await;
	}
}

async fn queue(s: &Scenario) -> Value {
	s.card().await["work_queues"][0].clone()
}

fn n(queue: &Value, field: &str) -> u64 {
	queue[field]
		.as_u64()
		.unwrap_or_else(|| panic!("{field} is not a number in {queue}"))
}

/// Whether the Card and the Conductor Run are still open, for failure messages.
async fn card_state(s: &Scenario) -> String {
	let closed = text(
		s,
		&format!(
			"SELECT closed_at::text || ' / archived ' || coalesce(archived_at::text, '-') FROM threads WHERE id = '{}'",
			s.thread
		),
	)
	.await;
	let run = aidash_server::database::test_root(async |outside| {
		s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await
	})
	.await
	.unwrap();
	format!(
		"Card closed_at {closed:?}; Conductor phase {:?}, team_wait {}",
		run.phase(),
		run.recovery.team_wait
	)
}

/// Tick the worker until the queue summary satisfies `reached`.
async fn tick_until_queue(s: &Scenario, what: &str, reached: impl Fn(&Value) -> bool) -> Value {
	let worker = worker(s);
	for _ in 0..400 {
		let queue = queue(s).await;
		if reached(&queue) {
			return queue;
		}
		tick(&worker).await;
	}
	panic!(
		"the queue never reached: {what}: {}\n{}",
		queue(s).await,
		card_state(s).await
	);
}

async fn settled(s: &Scenario, count: u64) -> Value {
	tick_until_queue(s, &format!("{count} items completed"), |q| {
		n(q, "completed") == count
	})
	.await
}

fn items_in(queue: &Value, status: &str) -> Vec<String> {
	queue["items"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|item| item["status"] == status)
		.map(|item| item["item_id"].as_str().unwrap().to_owned())
		.collect()
}

fn child_of(queue: &Value, item_id: &str) -> Uuid {
	let item = queue["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|item| item["item_id"] == item_id)
		.unwrap_or_else(|| panic!("no item {item_id} in {queue}"));
	serde_json::from_value(item["child_task_id"].clone())
		.unwrap_or_else(|_| panic!("item {item_id} has no child Task in {queue}"))
}

/// These queues have exactly one Participant per item. The host-owned Item
/// Task has no Run. Signals come from the Participant Task underneath it.
async fn item_runs(s: &Scenario, queue: &Value) -> BTreeMap<String, Run> {
	let tasks: BTreeMap<Uuid, String> = queue["items"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|item| item["child_task_id"].is_string())
		.map(|item| {
			(
				serde_json::from_value(item["participants"][0]["task_id"].clone()).unwrap(),
				item["item_id"].as_str().unwrap().to_owned(),
			)
		})
		.collect();
	aidash_server::database::test_root(async |outside| {
		s.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.filter_map(|run| tasks.get(&run.task_id).cloned().map(|id| (id, run)))
	.collect()
}

fn in_flight(runs: &BTreeMap<String, Run>) -> usize {
	runs.values()
		.filter(|run| !run.phase().is_terminal())
		.count()
}

async fn put_limit(s: &Scenario, body: Value) -> (u16, Value) {
	common::request(
		&s.app,
		&s.token,
		"PUT",
		&format!("/api/threads/{}/queues/{QUEUE}/limit", s.thread),
		body,
	)
	.await
}

// ---- #1 #2 #3: the start ---------------------------------------------------

#[rstest::rstest]
#[case::participant_returns(true)]
#[case::item_impossible(false)]
#[tokio::test]
async fn planned_queue_notices_bind_messages_in_the_conductors_thread(
	#[case] pass_to_participant: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plan = Plan::default();
	// The collector closes the Task after a successful Pass. An impossible
	// item instead reports its failure directly to the Conductor.
	if !pass_to_participant {
		plan.judge
			.insert("i01".into(), VecDeque::from([say(IMPOSSIBLE)]));
	}
	let document = json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"batch","deliverable":"Processed items","completion_criteria":"Every item is processed.",
		"topology":queue_document(1),"dependencies":[]
	}}]});
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	plan.conductor = VecDeque::from([
		call("goal_propose", json!({"goal":"Process every item."})),
		call("task_plan_apply", json!({"document":document.to_string()})),
	]);
	scenario.respond_with(serve(Arc::new(Mutex::new(plan))));
	let worker = worker(&scenario);
	let store = &scenario.runtime.store;
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	let inputs = loop {
		let inputs =
			test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, scenario.run).await)
				.await
				.unwrap();
		let result = inputs.iter().any(|i| {
			if pass_to_participant {
				i.content.contains("Collected result 1.")
					&& i.idempotency_key.starts_with("team-notice:")
			} else {
				i.content
					.starts_with("Aidash notice [work_queue_item_not_settled]")
					&& i.content.contains("The item cannot be done.")
			}
		});
		if result
			&& inputs.iter().any(|i| {
				i.content
					.starts_with("Aidash notice [work_queue_wave_settled]")
					&& i.content.contains(r#""queue":"big""#)
			}) && scenario.card().await["task_plan"]["plan"]["entries"]["batch"]["execution"]
			== "finished"
		{
			break inputs;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"{}",
			scenario.card().await
		);
		tick(&worker).await;
	};
	let card = scenario.card().await;
	assert_eq!(
		card["task_plan"]["plan"]["entries"]["batch"]["execution"], "finished",
		"{card}"
	);
	let team: Uuid = serde_json::from_value(card["task_plan"]["cards"]["batch"].clone()).unwrap();
	assert_ne!(team, scenario.thread);
	let home = aidash_server::database::test_root(async |outside| {
		store
			.snapshot(outside, &TEST_FIXTURE, scenario.thread)
			.await
	})
	.await
	.unwrap();
	assert!(
		inputs
			.iter()
			.any(|i| i.content.starts_with("Aidash notice [work_queue_"))
	);
	// Every team notice the Conductor receives, including queue notices without
	// a recipient (#1530), must be readable from its own Thread.
	for input in &inputs {
		let queue_notice = input.content.starts_with("Aidash notice [work_queue_")
			|| input.content == "Task batch finished.";
		if !queue_notice && !input.idempotency_key.starts_with("team-notice:") {
			continue;
		}
		if queue_notice {
			assert_eq!(input.sender, "system");
		}
		assert!(
			home.messages
				.iter()
				.any(|m| input.binds_message(scenario.thread, m)),
			"unreadable notice in input {}",
			input.seq
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_queue_starts_with_four_items_in_flight_and_the_rest_pending(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 10, None).await;
	let q = queue(&s).await;
	assert_eq!(n(&q, "total"), 10, "{q}");
	assert_eq!(n(&q, "running"), 4, "{q}");
	assert_eq!(n(&q, "pending"), 6, "{q}");
	assert_eq!(n(&q, "current_concurrency"), 4, "{q}");
	assert!(q["max_concurrency"].is_null(), "{q}");
	// Card summary fields that are not about concurrency (S13).
	assert_eq!(q["queue"], QUEUE);
	let wave = q["current_wave"]
		.as_str()
		.expect("the source has a wave ID");
	assert!(Uuid::parse_str(wave).is_ok(), "{q}");
	assert!(
		q["items"]
			.as_array()
			.unwrap()
			.iter()
			.all(|item| item["wave"] == wave),
		"{q}"
	);
	for field in [
		"waiting_outage",
		"completed",
		"failed",
		"cancelled",
		"fold_conflicts",
	] {
		assert_eq!(n(&q, field), 0, "{field} in {q}");
	}
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert!(
		q["sign_in_hold"].is_null() && q["outage_hold"].is_null(),
		"{q}"
	);
	// Exactly the first four items run, each in its own child Task and Run.
	assert_eq!(items_in(&q, "running"), ["i01", "i02", "i03", "i04"], "{q}");
	let tasks: std::collections::BTreeSet<Uuid> = items_in(&q, "running")
		.iter()
		.map(|id| child_of(&q, id))
		.collect();
	assert_eq!(tasks.len(), 4, "four distinct child Tasks: {q}");
	let runs = item_runs(&s, &q).await;
	assert_eq!(runs.len(), 4, "only running items have a Run");
	assert!(runs.values().all(|run| !tasks.contains(&run.task_id)));
	assert_eq!(in_flight(&runs), 4);
	let conductor = aidash_server::database::test_root(async |outside| {
		s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await
	})
	.await
	.unwrap();
	assert_eq!(
		conductor.recovery.team_tasks.len(),
		1,
		"only the boundary participant wakes the Conductor"
	);
	assert!(
		conductor
			.recovery
			.team_tasks
			.iter()
			.all(|t| !tasks.contains(t))
	);
	for item in q["items"].as_array().unwrap() {
		assert_eq!(
			item["child_task_id"].is_string(),
			item["status"] == "running",
			"{item}"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn the_start_is_lowered_to_the_runnable_count_when_smaller(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 2, None).await;
	let q = queue(&s).await;
	assert_eq!(n(&q, "running"), 2, "{q}");
	assert_eq!(
		n(&q, "current_concurrency"),
		2,
		"ADR 0193 and #1403 decision 1: the start is lowered to the runnable count when smaller: {q}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_person_limit_lowers_the_start_and_an_edit_applies_from_the_next_slot(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 10, Some(2)).await;
	let q = queue(&s).await;
	assert_eq!((n(&q, "running"), n(&q, "pending")), (2, 8), "{q}");
	assert_eq!(n(&q, "current_concurrency"), 2, "{q}");
	assert_eq!(n(&q, "max_concurrency"), 2, "{q}");

	// A lower limit keeps the running items and only stops new starts.
	let (status, applied) = put_limit(
		&s,
		json!({"expected_revision":1,"max_concurrency":1,"why_limit":"Protect the renderer quota"}),
	)
	.await;
	assert_eq!(status, 200, "{applied}");
	let q = queue(&s).await;
	assert_eq!(n(&q, "current_concurrency"), 1, "{q}");
	assert_eq!(
		n(&q, "running"),
		2,
		"running items are never cancelled: {q}"
	);
	assert_eq!(in_flight(&item_runs(&s, &q).await), 2);

	let q = settled(&s, 1).await;
	assert_eq!(
		(n(&q, "running"), n(&q, "pending")),
		(1, 8),
		"one running item fills the new limit of 1, so nothing starts: {q}"
	);
	let q = settled(&s, 2).await;
	assert_eq!(
		(n(&q, "running"), n(&q, "pending")),
		(1, 7),
		"with none running, exactly one starts: {q}"
	);

	// Clearing the ceiling returns the queue to slow start from where it is:
	// the learned limit is 1 and grows again from the next evaluation.
	let (status, cleared) = put_limit(&s, json!({"expected_revision":2})).await;
	assert_eq!(status, 200, "{cleared}");
	let q = queue(&s).await;
	assert!(q["max_concurrency"].is_null(), "{q}");
	assert_eq!(n(&q, "current_concurrency"), 1, "{q}");
	evaluate(&s).await;
	let q = queue(&s).await;
	assert_eq!(
		n(&q, "current_concurrency"),
		2,
		"slow start doubles 1 to 2: {q}"
	);
	assert_eq!(n(&q, "running"), 2, "the new slot starts an item: {q}");
}

// ---- #4 #5 #9 #11: growth ---------------------------------------------------

#[rstest::rstest]
#[tokio::test]
async fn slow_start_doubles_once_per_evaluation_after_a_full_round_of_responses(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 16, None).await;
	let mut now = folded_queue(&s).await.last_evaluated_at.unwrap();
	let worker = worker(&s);
	let mut given = 0;
	let grown = loop {
		// The worker takes the running items in turn, so this follows their
		// responses and not the completed items.
		let expected = given + 1;
		for _ in 0..80 {
			tick(&worker).await;
			given = responses(&s).await;
			if given >= expected {
				break;
			}
		}
		assert_eq!(given, expected, "a worker step gives one response");
		// Replay the normal evaluation cadence around each real response.
		// Between passes, a loaded CI host can spend more than the permitted
		// gap driving one item even though the production loop runs separately.
		now += Span::seconds(5);
		let finished_at = now - Span::seconds(1);
		exec(
			&s,
			&format!(
				"WITH latest AS (
				   SELECT a.id FROM inference_attempts a
				   JOIN task_executions r ON r.id = a.run_id AND r.tenant = a.tenant
				   JOIN tasks t ON t.id = r.task_id AND t.tenant = r.tenant
				   WHERE t.work_queue_item_task_id IS NOT NULL
				     AND a.outcome = 'accepted' AND a.throttle_status IS NULL
				   ORDER BY a.started_at DESC LIMIT 1
				 )
				 UPDATE inference_attempts SET finished_at = '{finished_at}'
				 WHERE id IN (SELECT id FROM latest)",
			),
		)
		.await;
		evaluate_at(&s, now).await;
		let q = queue(&s).await;
		let limit = n(&q, "current_concurrency");
		// A round is `current_limit` responses; not before.
		assert_eq!(
			limit,
			if given >= 4 { 8 } else { 4 },
			"{given} responses: {q}"
		);
		if limit == 8 {
			assert_eq!(n(&q, "running"), 8, "the doubled window is filled: {q}");
			break q;
		}
		assert!(given < 8, "no growth after {given} responses: {q}");
	};
	assert_eq!(n(&grown, "total"), 16);
	// Once per evaluation, however many responses: an immediate second pass
	// has no new round and does not double again.
	evaluate_at(&s, now).await;
	let q = queue(&s).await;
	assert_eq!(n(&q, "current_concurrency"), 8, "{q}");
	let scaler = scaler(&s).await;
	assert!(scaler["ssthresh"].is_null(), "no congestion yet: {scaler}");
}

#[rstest::rstest]
#[tokio::test]
async fn a_person_limit_is_a_ceiling_for_growth_and_dispatch(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 10, Some(3)).await;
	for done in 1..=5 {
		let q = settled(&s, done).await;
		assert!(n(&q, "running") <= 3, "{q}");
		evaluate(&s).await;
		let q = queue(&s).await;
		assert_eq!(n(&q, "current_concurrency"), 3, "{done} done: {q}");
		assert!(n(&q, "running") <= 3, "{q}");
		assert!(in_flight(&item_runs(&s, &q).await) <= 3);
	}
	assert!(responses(&s).await >= 5);
}

#[rstest::rstest]
#[tokio::test]
async fn an_unfilled_window_does_not_count_a_round(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// Five items: after four settle, one runs in a window of four.
	let (s, _) = open_queue(&fixture, 5, None).await;
	let q = settled(&s, 4).await;
	assert_eq!(n(&q, "running"), 1, "{q}");
	assert!(responses(&s).await >= 4, "enough responses for a round");
	evaluate(&s).await;
	let q = queue(&s).await;
	assert_eq!(
		n(&q, "current_concurrency"),
		4,
		"RFC 7661: a window that is not full proves nothing: {q}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_full_window_with_no_responses_grows_after_a_quiet_minute(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 32, None).await;
	// Four items run and nobody ticks them: a long command gives no responses.
	evaluate(&s).await;
	let q = queue(&s).await;
	assert_eq!(
		(n(&q, "current_concurrency"), n(&q, "running")),
		(4, 4),
		"{q}"
	);
	quiet_minute(&s).await;
	let q = queue(&s).await;
	assert_eq!(
		n(&q, "current_concurrency"),
		8,
		"a quiet round completes: {q}"
	);
	assert_eq!(n(&q, "running"), 8, "{q}");
	// Repeat with the 28-item initial backlog from #1673, retaining the
	// simulated clock so that the second full round grows from 8 to 16.
	let start = folded_queue(&s).await.last_evaluated_at.unwrap();
	for tick in 1..=12 {
		evaluate_at(&s, start + Span::seconds(5 * tick)).await;
	}
	let q = queue(&s).await;
	assert_eq!(
		(
			n(&q, "current_concurrency"),
			n(&q, "running"),
			n(&q, "pending")
		),
		(16, 16, 16),
		"{q}"
	);
	use aidash_domain::topology::journal::Change;
	use std::collections::BTreeSet;
	let events = committed_changes(&s, &[s.thread]).await;
	let mut starts = BTreeSet::new();
	let mut observations = BTreeSet::new();
	for (tx, event) in events {
		match event.change {
			Change::Evaluated { .. } => {
				observations.insert(tx);
			}
			Change::ItemDispatched { .. } => {
				assert!(starts.insert(tx), "two Items started together");
			}
			_ => {}
		}
	}
	assert_eq!(starts.len(), 16);
	assert!(!observations.is_empty());
	assert!(
		observations.is_disjoint(&starts),
		"a rolled-back start would lose scaling observations"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn responses_given_before_the_first_pass_still_count(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// B8: a never-evaluated queue read only the last 5 s, so the responses its
	// items gave since they started were dropped when the first pass came late.
	let (s, _) = open_queue(&fixture, 10, None).await;
	let first = item_runs(&s, &queue(&s).await).await;
	assert_eq!(first.len(), 4);
	settled(&s, 4).await;
	assert_eq!(responses(&s).await, 4);
	// A loaded host may take longer than the 60 s lookback to drive four
	// items. Place the actual accepted responses six seconds before the
	// first pass, outside a single evaluation interval but inside that cap.
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let finished = Utc::now();
	let stamp = Query::update()
		.table(Alias::new("inference_attempts"))
		.value("finished_at", Expr::value(finished))
		.and_where(Expr::col("run_id").is_in(first.values().map(|run| Expr::value(run.id))))
		.and_where(Expr::col("outcome").eq("accepted"))
		.and_where(Expr::col("throttle_status").is_null())
		.to_string(PostgresQueryBuilder);
	exec(&s, &stamp).await;
	evaluate_at(&s, finished + Span::seconds(6)).await;
	let q = queue(&s).await;
	assert_eq!(
		n(&q, "current_concurrency"),
		8,
		"four responses are a full round however late the first pass comes: {q}"
	);
}

// ---- #7 #8 #20-#24: Throttle -------------------------------------------------

#[rstest::rstest]
#[tokio::test]
async fn a_throttle_halves_the_queue_holds_dispatch_and_makes_the_item_wait_without_spending_an_attempt(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plan = Plan::default();
	plan.work.insert(
		"i01".into(),
		VecDeque::from([http_failure(429, Some(300)), say("Done i01.")]),
	);
	let (s, plan) = open_queue_with(&fixture, queue_document(12), None, plan).await;
	let w = worker(&s);
	for _ in 0..200 {
		if throttle_rows(&s).await > 0 {
			break;
		}
		tick(&w).await;
	}
	assert_eq!(throttle_rows(&s).await, 1, "the provider's 429 is recorded");
	assert_eq!(
		count(
			&s,
			"SELECT count(*) FROM inference_attempts WHERE throttle_status = 429 AND retry_after_ms = 300000 AND outcome IS NOT NULL"
		)
		.await,
		1,
		"the Throttle sits on its attempt with the Retry-After"
	);
	// The item Run waits for the Retry-After and has spent no attempt.
	let q = queue(&s).await;
	let runs = item_runs(&s, &q).await;
	let waiting = &runs["i01"];
	assert!(!waiting.phase().is_terminal(), "{:?}", waiting.causes);
	let retry = waiting
		.recovery
		.retry
		.as_ref()
		.expect("a retry is scheduled");
	assert_eq!(retry.count, 0, "a Throttle spends no attempt");
	assert!(
		retry.at > Utc::now() + Span::seconds(200),
		"the Run waits the stated 300 s: {:?}",
		retry.at
	);
	// A queue item's Throttle is no Shared Outage: its siblings go on.
	assert_eq!(
		count(
			&s,
			"SELECT count(*) FROM dependency_outages WHERE state->>'open' IS NOT NULL"
		)
		.await,
		0
	);

	// The pass halves 4 to 2 and holds new dispatch until the Retry-After.
	evaluate(&s).await;
	let q = queue(&s).await;
	assert_eq!(n(&q, "current_concurrency"), 2, "{q}");
	let state = scaler(&s).await;
	assert_eq!(state["ssthresh"], 2, "{state}");
	assert!(state["dispatch_hold_until"].is_string(), "{state}");
	assert!(
		items_in(&q, "running").contains(&"i01".to_owned()),
		"the throttled item is never cancelled: {q}"
	);
	// Another pass within the holdoff does not halve again (D9).
	evaluate(&s).await;
	assert_eq!(n(&queue(&s).await, "current_concurrency"), 2);

	// Siblings finish while i01 waits. The limit is 2 and one item runs, but
	// the hold keeps the next item from starting.
	let pending = n(&queue(&s).await, "pending");
	let q = tick_until_queue(&s, "only the throttled item runs", |q| {
		items_in(q, "running") == ["i01"]
	})
	.await;
	assert_eq!(
		n(&q, "pending"),
		pending,
		"nothing starts under the hold: {q}"
	);
	assert_eq!(plan.lock().unwrap().work_calls["i01"], 1);

	// The Retry-After passes.
	exec(
		&s,
		"UPDATE inference_attempts SET throttled_at = throttled_at - interval '400 seconds' WHERE throttle_status IS NOT NULL",
	)
	.await;
	let mut tx = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			waiting.id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					Alias::new("pending"),
					Expr::cust(
						"jsonb_set(pending, '{recovery,retry,at}', to_jsonb(clock_timestamp()))",
					),
				)
				.and_where(Expr::col("id").eq(Expr::value(waiting.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	evaluate_at(&s, Utc::now() + Span::seconds(301)).await;
	let q = queue(&s).await;
	assert_eq!(n(&q, "current_concurrency"), 2, "no second halving: {q}");
	assert_eq!(
		(n(&q, "running"), n(&q, "pending")),
		(2, pending - 1),
		"dispatch resumes into the free slot: {q}"
	);
	// The throttled item ends normally on its second request.
	tick_until_queue(&s, "i01 completed", |q| {
		items_in(q, "completed").contains(&"i01".to_owned())
	})
	.await;
	assert_eq!(plan.lock().unwrap().work_calls["i01"], 2);
}

#[rstest::rstest]
#[tokio::test]
async fn a_sustained_throttle_pauses_only_its_item_before_another_send(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_domain::RunControl;
	use reinhardt::query::ExprTrait;

	let mut plan = Plan::default();
	plan.work
		.insert("i01".into(), VecDeque::from([http_failure(429, Some(300))]));
	let (s, plan) = open_queue_with(&fixture, queue_document(8), None, plan).await;
	let w = worker(&s);
	for _ in 0..200 {
		if throttle_rows(&s).await > 0 {
			break;
		}
		tick(&w).await;
	}
	assert_eq!(throttle_rows(&s).await, 1);
	let mut runs = item_runs(&s, &queue(&s).await).await;
	let waiting = runs.get_mut("i01").unwrap();

	// Move only the persisted item clock and its wakeup. Keep the real
	// provider receipt and let the worker decide what happens at the bound.
	let now = Utc::now();
	waiting.recovery.outage.as_mut().unwrap().started_at = now - Span::hours(24);
	waiting.recovery.retry.as_mut().unwrap().at = now;
	let mut tx = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			waiting.id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("pending"), waiting.stored_pending().unwrap())
				.and_where(Expr::col("id").eq(Expr::value(waiting.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	for _ in 0..100 {
		tick(&w).await;
		if test_root(async |outside| {
			s.runtime
				.store
				.run(outside, &TEST_FIXTURE, waiting.id)
				.await
		})
		.await
		.unwrap()
		.control == RunControl::Paused
		{
			break;
		}
	}
	let runs = item_runs(&s, &queue(&s).await).await;
	assert_eq!(runs["i01"].control, RunControl::Paused);
	assert!(runs.len() > 1);
	assert!(
		runs.iter()
			.all(|(id, run)| id == "i01" || run.control != RunControl::Paused)
	);
	assert_eq!(plan.lock().unwrap().work_calls["i01"], 1);
	assert!(
		test_root(async |outside| s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await)
			.await
			.unwrap()
			.control != RunControl::Paused
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_503_without_retry_after_is_not_congestion(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plan = Plan::default();
	plan.work
		.insert("i01".into(), VecDeque::from([http_failure(503, None)]));
	let (s, plan) = open_queue_with(&fixture, queue_document(8), None, plan).await;
	let w = worker(&s);
	for _ in 0..200 {
		if plan
			.lock()
			.unwrap()
			.work_calls
			.get("i01")
			.copied()
			.unwrap_or(0)
			>= 1
		{
			break;
		}
		tick(&w).await;
	}
	assert_eq!(
		plan.lock().unwrap().work_calls["i01"],
		1,
		"the 503 was served"
	);
	assert_eq!(throttle_rows(&s).await, 0, "a bare 503 is no Throttle");
	evaluate(&s).await;
	let q = queue(&s).await;
	assert_eq!(n(&q, "current_concurrency"), 4, "{q}");
	assert!(scaler(&s).await["ssthresh"].is_null());
}

#[rstest::rstest]
#[tokio::test]
async fn an_ordinary_run_that_is_throttled_waits_in_a_shared_outage(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// The contrast of #1403 decisions 7 and 10: a queue item's Throttle is no
	// outage, an ordinary Run's is, and it parks the Run behind the Shared
	// Outage gate instead of failing it.
	let s = Scenario::open(
		&fixture,
		false,
		vec![
			http_failure(429, Some(1)),
			call("goal_propose", json!({"goal": "Check the report."})),
		],
	)
	.await;
	let w = worker(&s);
	for _ in 0..50 {
		tick(&w).await;
		if throttle_rows(&s).await > 0 {
			break;
		}
	}
	assert_eq!(throttle_rows(&s).await, 1);
	let run = aidash_server::database::test_root(async |outside| {
		s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await
	})
	.await
	.unwrap();
	assert!(!run.phase().is_terminal(), "{:?}", run.causes);
	assert_eq!(
		count(
			&s,
			"SELECT count(*) FROM dependency_outages WHERE state->>'open' IS NOT NULL"
		)
		.await,
		1,
		"an ordinary Run's Throttle opens a Shared Outage"
	);
}

// ---- #16 #18 #19: host load -------------------------------------------------

#[rstest::rstest]
#[case::unschedulable("unschedulable")]
#[case::budget_after_backoff("budget")]
#[tokio::test]
async fn an_item_waiting_for_pod_capacity_halves_the_queue_and_stops_new_starts(
	#[case] kind: &str,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 12, None).await;
	let q = queue(&s).await;
	let runs = item_runs(&s, &q).await;
	let waiting_task = runs["i01"].task_id;
	let waiting_run = runs["i01"].id;
	// Keep the fixture's provider from completing the item whose Pod is waiting.
	use reinhardt::query::{Expr, ExprTrait as _};
	let mut tx = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			waiting_run,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("control", "PAUSED")
				.value_expr(
					reinhardt::query::Alias::new("control_source"),
					Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN 'system' ELSE control_source END"),
				)
				.value_expr(
					reinhardt::query::Alias::new("control_revision"),
					Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
				)
				.and_where(Expr::col("id").eq(Expr::value(waiting_run)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	pod_capacity_wait(&s, waiting_task, kind).await;
	evaluate(&s).await;
	let q = queue(&s).await;
	assert_eq!(n(&q, "current_concurrency"), 2, "capacity wait halves: {q}");
	assert_eq!(n(&q, "running"), 4, "{q}");
	let observation = folded_queue(&s).await;
	assert!(observation.capacity_waiting);
	let observed_at = observation.last_evaluated_at.unwrap();
	// Siblings finish: with the limit at 2 a slot is free, but nothing new
	// starts while an item waits for capacity (decision 12).
	let q = settled(&s, 3).await;
	assert_eq!((n(&q, "running"), n(&q, "pending")), (1, 8), "{q}");
	evaluate_at(&s, observed_at).await;
	let q = queue(&s).await;
	assert_eq!((n(&q, "running"), n(&q, "pending")), (1, 8), "{q}");
	// Capacity comes back: the next pass dispatches again.
	exec(&s, "DELETE FROM execution_task_capacity_waits").await;
	// A replay of the previous tick must not take a second observation.
	evaluate_at(&s, observed_at + Span::seconds(5)).await;
	let q = queue(&s).await;
	assert_eq!(
		(n(&q, "running"), n(&q, "pending")),
		(2, 7),
		"dispatch resumes once nothing waits: {q}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_pod_capacity_return_requeues_the_item_with_a_fresh_child(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 1, None).await;
	let prior = queue(&s).await;
	let old_task = child_of(&prior, "i01");
	let old_worker = item_runs(&s, &prior).await["i01"].task_id;
	// Seed the marker the placement deadline writes before the child settles.
	pod_capacity_wait(&s, old_worker, "returned").await;
	let pending = tick_until_queue(&s, "the item returned for capacity", |q| {
		n(q, "pending") == 1
	})
	.await;
	assert_eq!(pending["items"][0]["error"], json!("capacity"), "{pending}");
	assert!(pending["items"][0]["child_task_id"].is_null(), "{pending}");
	assert_eq!(pending["circuit_broken"], json!(false), "{pending}");
	evaluate(&s).await;
	let retried = queue(&s).await;
	assert_eq!(n(&retried, "running"), 1, "{retried}");
	assert_ne!(child_of(&retried, "i01"), old_task);
	assert_ne!(item_runs(&s, &retried).await["i01"].task_id, old_worker);
	// The replacement may commit before its immediate dispatch times out.
	// Drive the server's periodic evaluator too, but only after observing the
	// capacity return and the new Task so it cannot mask early readmission.
	let done = work_queue_items::tick_until_card(&s, "replacement completed", 400, |card| {
		n(work_queue_items::queue_summary(card, QUEUE), "completed") == 1
	})
	.await;
	let history = work_queue_items::item_record(&done, QUEUE, "i01")["history"]
		.as_array()
		.unwrap();
	for (operation, expected) in [("capacity_return", 1), ("start", 2), ("host_return", 1)] {
		assert_eq!(
			history
				.iter()
				.filter(|event| event["operation"] == operation)
				.count(),
			expected,
			"{operation} in {done}"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn an_item_run_due_for_ten_seconds_without_a_worker_halves_the_queue_once_per_holdoff(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 12, None).await;
	let q = queue(&s).await;
	let runs = item_runs(&s, &q).await;
	let ids: Vec<String> = runs.values().map(|run| format!("'{}'", run.id)).collect();
	let ids = ids.join(",");
	let mut run_ids: Vec<Uuid> = runs.values().map(|run| run.id).collect();
	run_ids.sort_unstable();
	// Every Run is overdue but holds a live lease: a worker has it.
	let mut tx = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		run_ids
			.iter()
			.copied()
			.map(aidash_server::database::lock_order::LockKey::Uuid)
			.collect(),
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("updated_at"),
					reinhardt::query::Expr::cust("now() - interval '15 seconds'"),
				)
				.value_expr(
					reinhardt::query::Alias::new("lease_owner"),
					reinhardt::query::Expr::cust("gen_random_uuid()"),
				)
				.and_where(
					reinhardt::query::Expr::col("id")
						.is_in(run_ids.iter().copied().map(reinhardt::query::Expr::value)),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::native::query(&format!(
		"INSERT INTO run_leases (run_id, tenant, owner, until) \
		 SELECT id, tenant, lease_owner, now() + interval '5 minutes' FROM task_executions WHERE id IN ({ids}) \
		 ON CONFLICT (run_id) DO UPDATE SET owner = EXCLUDED.owner, until = EXCLUDED.until"
	))
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	evaluate_without_refresh(&s).await;
	assert_eq!(
		n(&queue(&s).await, "current_concurrency"),
		4,
		"leased Runs are not waiting"
	);
	// One loses its lease: it is due and no worker took it for over 10 s.
	let one = runs["i01"].id;
	let mut tx = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::native::query(&format!(
		"DELETE FROM run_leases WHERE run_id = '{one}'"
	))
	.execute(&mut *tx)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(one)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("lease_owner"),
					reinhardt::query::Expr::null(),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(one)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	evaluate_without_refresh(&s).await;
	assert_eq!(
		n(&queue(&s).await, "current_concurrency"),
		2,
		"a scheduling delay is congestion"
	);
	// A second pass inside the 30 s holdoff does not halve again.
	evaluate_without_refresh(&s).await;
	assert_eq!(n(&queue(&s).await, "current_concurrency"), 2);
	// While the delay persists it halves again once the holdoff has passed,
	// down to 1 and no further (B9, as decision 8 intends).
	for seconds in [31, 62] {
		work_queue_evaluation_pass(&s.runtime, Utc::now() + Span::seconds(seconds))
			.await
			.unwrap();
		assert_eq!(n(&queue(&s).await, "current_concurrency"), 1);
	}
}

// ---- #27-#31: outcomes ------------------------------------------------------

/// Fill a window of 8 with no model response at all: a quiet minute with the
/// window full doubles it (#1403 decision 4). Every item of up to 8 then runs
/// at once, so no outcome depends on a later dispatch.
async fn grow_to_eight(s: &Scenario) {
	evaluate(s).await;
	quiet_minute(s).await;
	let q = queue(s).await;
	assert_eq!(n(&q, "current_concurrency"), 8, "{q}");
}

async fn resume_as_person(s: &Scenario) -> (u16, Value) {
	let resumed = common::request(
		&s.app,
		&s.token,
		"POST",
		&format!("/api/threads/{}/queues/{QUEUE}/resume", s.thread),
		json!({}),
	)
	.await;
	// The server's evaluation loop starts the resumed items.
	evaluate(s).await;
	resumed
}

/// The Conductor's `queue_resume`, as the step that calls it ends: the step's
/// completion starts the resumed items.
async fn resume_as_conductor(s: &Scenario, key: &str) -> Value {
	use aidash_server::authorization::services::execution::StepAuthority;
	let root = aidash_server::database::test_root(async |outside| {
		s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await
	})
	.await
	.unwrap();
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &s.runtime, &root).await)
			.await
			.unwrap();
	let result = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue": QUEUE}),
			key,
		)
		.await
		.unwrap();
	evaluate(s).await;
	result
}

/// Five initial failures hold the queue instead of cancelling it (#1849).
/// Running items finish and join the hold, the items that never started stay
/// pending, and a person's resume retries the failures from new Item Tasks.
#[rstest::rstest]
#[tokio::test]
async fn five_impossible_items_with_no_success_hold_the_queue_until_a_person_resumes_it(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plan = Plan::default();
	for id in 1..=12 {
		plan.judge
			.insert(format!("i{id:02}"), VecDeque::from([say(IMPOSSIBLE)]));
	}
	let (s, plan) = open_queue_with(&fixture, queue_document(12), None, plan).await;
	grow_to_eight(&s).await;
	let q = tick_until_queue(&s, "a Breaker Hold with nothing running", |q| {
		q["circuit_broken"] == true && n(q, "running") == 0
	})
	.await;
	// An item that never started would fail on its first run after the resume.
	plan.lock().unwrap().judge.clear();
	// Freed slots start pending items until the fifth failure, so how many
	// never started depends on timing. None is cancelled.
	assert!(n(&q, "failed") >= 5, "{q}");
	assert_eq!(
		(
			n(&q, "pending") + n(&q, "failed"),
			n(&q, "cancelled"),
			n(&q, "completed")
		),
		(12, 0, 0),
		"the hold keeps the items that never started: {q}"
	);
	let held = items_in(&q, "failed");
	assert_eq!(q["breaker_hold"]["failed_items"], json!(held), "{q}");
	assert_eq!(q["breaker_hold"]["conductor_resumes_left"], 2, "{q}");
	assert_eq!(q["breaker_hold"]["person_required"], false, "{q}");
	assert_eq!(
		n(&q, "current_concurrency"),
		8,
		"outcomes never change concurrency: {q}"
	);
	// Each started item names its Item Output Folder in its Item Task's Thread.
	for id in &held {
		let item = q["items"]
			.as_array()
			.unwrap()
			.iter()
			.find(|item| item["item_id"] == id.as_str())
			.unwrap();
		let dir = item["output_dir"].as_str().unwrap();
		assert!(
			dir.starts_with("/work/threads/") && dir.ends_with(&format!("/queues/{QUEUE}/{id}/")),
			"{item}"
		);
	}
	let failed: BTreeMap<String, Uuid> = held
		.iter()
		.map(|id| (id.clone(), child_of(&q, id)))
		.collect();
	let (status, resumed) = resume_as_person(&s).await;
	assert_eq!(status, 200, "{resumed}");
	assert!(resumed["breaker_hold"].is_null(), "{resumed}");
	assert_eq!(n(&resumed, "pending"), 12, "{resumed}");
	// Only attempts before the hold were scripted to fail, so every item completes.
	let q = settled(&s, 12).await;
	assert_eq!((n(&q, "failed"), n(&q, "cancelled")), (0, 0), "{q}");
	for (id, first) in failed {
		assert_ne!(
			child_of(&q, &id),
			first,
			"{id} retries from a new Item Task"
		);
	}
	// Nothing is held any more.
	let (status, refused) = resume_as_person(&s).await;
	assert_eq!(status, 409, "{refused}");
}

/// The Conductor resumes a hold with `queue_resume`. The held items run before
/// the items that never started, and a replayed call spends no second resume.
#[rstest::rstest]
#[tokio::test]
async fn the_conductor_resumes_a_breaker_hold_and_the_held_items_run_first(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plan = Plan::default();
	for id in 1..=6 {
		plan.judge
			.insert(format!("i{id:02}"), VecDeque::from([say(IMPOSSIBLE)]));
	}
	// Two items at a time make the order of starts visible.
	let (s, _) = open_queue_with(&fixture, queue_document(8), Some(2), plan).await;
	let q = tick_until_queue(&s, "a Breaker Hold with nothing running", |q| {
		q["circuit_broken"] == true && n(q, "running") == 0
	})
	.await;
	assert_eq!(items_in(&q, "pending"), ["i07", "i08"], "{q}");
	let held = items_in(&q, "failed");
	assert_eq!(held, ["i01", "i02", "i03", "i04", "i05", "i06"], "{q}");
	let first: Vec<Uuid> = held.iter().map(|id| child_of(&q, id)).collect();
	for _ in 0..2 {
		let resumed = resume_as_conductor(&s, "resume-1").await;
		assert_eq!(resumed["status"], "resumed", "{resumed}");
		assert!(resumed["queue"]["breaker_hold"].is_null(), "{resumed}");
	}
	let q = settled(&s, 8).await;
	let retried: Vec<Uuid> = held.iter().map(|id| child_of(&q, id)).collect();
	for (before, after) in first.iter().zip(&retried) {
		assert_ne!(before, after, "a retry starts a new Item Task");
	}
	let list = |ids: &[Uuid]| {
		ids.iter()
			.map(|id| format!("'{id}'"))
			.collect::<Vec<_>>()
			.join(",")
	};
	let fresh = [child_of(&q, "i07"), child_of(&q, "i08")];
	let late = count(
		&s,
		&format!(
			"SELECT count(*) FROM tasks WHERE id IN ({}) AND created_at > (SELECT min(created_at) FROM tasks WHERE id IN ({}))",
			list(&retried),
			list(&fresh)
		),
	)
	.await;
	assert_eq!(late, 0, "every held item starts before a fresh one");
	// One resume was spent: the replayed call key did not count twice.
	let folded = folded_queue(&s).await;
	assert_eq!(folded.state.circuit_breaker.conductor_resumes, 1);
}

/// The Conductor resumes a hold twice. The third hold is the person's: the
/// Conductor's resume is refused, the Card's Thread tells the person, and the
/// person's resume runs the held items to completion (#1849).
#[rstest::rstest]
#[tokio::test]
async fn the_third_breaker_hold_waits_for_a_person(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plan = Plan::default();
	for id in 1..=5 {
		plan.judge.insert(
			format!("i{id:02}"),
			VecDeque::from([say(IMPOSSIBLE), say(IMPOSSIBLE), say(IMPOSSIBLE)]),
		);
	}
	let (s, _) = open_queue_with(&fixture, queue_document(6), Some(1), plan).await;
	for (resume, left) in [("resume-1", 2), ("resume-2", 1)] {
		let q = tick_until_queue(&s, "a Breaker Hold with nothing running", |q| {
			q["breaker_hold"]["conductor_resumes_left"] == left && n(q, "running") == 0
		})
		.await;
		assert_eq!(items_in(&q, "pending"), ["i06"], "{q}");
		let resumed = resume_as_conductor(&s, resume).await;
		assert_eq!(resumed["status"], "resumed", "{resumed}");
	}
	let q = tick_until_queue(&s, "a hold only a person may resume", |q| {
		q["breaker_hold"]["person_required"] == true && n(q, "running") == 0
	})
	.await;
	assert_eq!(q["breaker_hold"]["conductor_resumes_left"], 0, "{q}");
	let refused = resume_as_conductor(&s, "resume-3").await;
	assert_eq!(refused["status"], "refused", "{refused}");
	let (status, history) = common::get(
		&s.app,
		&s.token,
		&format!("/api/threads/{}/message-history", s.thread),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	let told: Vec<_> = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|m| m.to_string().contains("the Conductor has used its resumes"))
		.collect();
	assert_eq!(told.len(), 1, "{history}");
	let (status, resumed) = resume_as_person(&s).await;
	assert_eq!(status, 200, "{resumed}");
	let q = settled(&s, 6).await;
	assert_eq!(n(&q, "failed"), 0, "{q}");
	assert_eq!(folded_queue(&s).await.state.circuit_breaker.trips, 3);
}

/// A Conductor pinned before `queue_resume` cannot resume a hold, so its first
/// hold is already the person's: the Card's Thread tells them (#1849).
#[rstest::rstest]
#[tokio::test]
async fn a_conductor_pinned_before_queue_resume_leaves_its_first_hold_to_a_person(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plan = Plan::default();
	for id in 1..=5 {
		plan.judge
			.insert(format!("i{id:02}"), VecDeque::from([say(IMPOSSIBLE)]));
	}
	let (s, _) = open_queue_pinned(
		&fixture,
		queue_document(6),
		Some(1),
		plan,
		Some(aidash_domain::tool::conductor::SETTLEMENT_VERSION),
	)
	.await;
	let q = tick_until_queue(&s, "a Breaker Hold with nothing running", |q| {
		q["circuit_broken"] == true && n(q, "running") == 0
	})
	.await;
	assert_eq!(items_in(&q, "pending"), ["i06"], "{q}");
	assert_eq!(q["breaker_hold"]["conductor_resumes_left"], 0, "{q}");
	assert_eq!(q["breaker_hold"]["person_required"], true, "{q}");
	let (status, history) = common::get(
		&s.app,
		&s.token,
		&format!("/api/threads/{}/message-history", s.thread),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	let told = history["messages"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|m| m.to_string().contains("only a person can resume it"))
		.count();
	assert_eq!(told, 1, "{history}");
	let (status, resumed) = resume_as_person(&s).await;
	assert_eq!(status, 200, "{resumed}");
	let q = settled(&s, 6).await;
	assert_eq!(n(&q, "failed"), 0, "{q}");
}

/// A success during a Breaker Hold resumes the queue by itself and spends no
/// Conductor resume. i06 waits out a Retry-After, so it is still running when
/// the fifth failure trips the breaker (#1849).
#[rstest::rstest]
#[tokio::test]
async fn a_success_during_a_breaker_hold_resumes_the_queue(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plan = Plan::default();
	for id in 1..=5 {
		plan.judge
			.insert(format!("i{id:02}"), VecDeque::from([say(IMPOSSIBLE)]));
	}
	plan.work.insert(
		"i06".into(),
		VecDeque::from([http_failure(429, Some(300)), say("Done i06.")]),
	);
	let (s, _) = open_queue_with(&fixture, queue_document(6), None, plan).await;
	tick_until_queue(&s, "a Breaker Hold while i06 runs", |q| {
		q["circuit_broken"] == true && items_in(q, "running") == ["i06"]
	})
	.await;
	let w = worker(&s);
	for _ in 0..200 {
		if throttle_rows(&s).await > 0 {
			break;
		}
		tick(&w).await;
	}
	assert_eq!(throttle_rows(&s).await, 1, "i06 waits out its Retry-After");
	let q = queue(&s).await;
	assert_eq!(n(&q, "failed"), 5, "{q}");
	assert_eq!(items_in(&q, "running"), ["i06"], "{q}");
	assert_eq!(q["breaker_hold"]["conductor_resumes_left"], 2, "{q}");
	let first: BTreeMap<String, Uuid> = items_in(&q, "failed")
		.into_iter()
		.map(|id| {
			let child = child_of(&q, &id);
			(id, child)
		})
		.collect();
	// The Retry-After passes and i06 succeeds.
	let waiting = item_runs(&s, &q).await["i06"].id;
	exec(
		&s,
		"UPDATE inference_attempts SET throttled_at = throttled_at - interval '400 seconds' WHERE throttle_status IS NOT NULL",
	)
	.await;
	{
		let mut tx = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(waiting)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						reinhardt::query::Alias::new("pending"),
						reinhardt::query::Expr::cust(
							"jsonb_set(pending, '{recovery,retry,at}', to_jsonb(clock_timestamp()))",
						),
					)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(waiting)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let q = tick_until_queue(&s, "i06 completed", |q| {
		items_in(q, "completed").contains(&"i06".to_owned())
	})
	.await;
	assert!(
		q["breaker_hold"].is_null(),
		"the success resumes the queue: {q}"
	);
	// The server's evaluation loop starts the resumed items.
	evaluate_at(&s, Utc::now() + Span::seconds(301)).await;
	let q = settled(&s, 6).await;
	assert_eq!(n(&q, "failed"), 0, "{q}");
	for (id, before) in first {
		assert_ne!(
			child_of(&q, &id),
			before,
			"{id} retries from a new Item Task"
		);
	}
	let breaker = folded_queue(&s).await.state.circuit_breaker;
	assert_eq!((breaker.trips, breaker.conductor_resumes), (1, 0));
}

#[rstest::rstest]
#[tokio::test]
async fn one_confirmed_success_keeps_the_breaker_closed_through_five_failures(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut plan = Plan::default();
	for id in 2..=6 {
		plan.judge
			.insert(format!("i{id:02}"), VecDeque::from([say(IMPOSSIBLE)]));
	}
	let (s, _) = open_queue_with(&fixture, queue_document(8), None, plan).await;
	grow_to_eight(&s).await;
	let q = tick_until_queue(&s, "every item settled", |q| {
		n(q, "completed") + n(q, "failed") + n(q, "cancelled") == 8
	})
	.await;
	assert_eq!(
		(n(&q, "completed"), n(&q, "failed"), n(&q, "cancelled")),
		(3, 5, 0),
		"{q}"
	);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(n(&q, "current_concurrency"), 8, "{q}");
}

// ---- #36: stop --------------------------------------------------------------

#[rstest::rstest]
#[tokio::test]
async fn stopping_the_flow_cancels_every_item_and_nothing_revives_or_starts(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 6, None).await;
	let q = queue(&s).await;
	assert_eq!((n(&q, "running"), n(&q, "pending")), (4, 2), "{q}");
	let root = aidash_server::database::test_root(async |outside| {
		s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await
	})
	.await
	.unwrap()
	.task_id;
	let browser = common::BrowserMapping::new(&s.runtime, "acme", "alice").await;
	let (status, stopped) = browser
		.send(
			"POST",
			&format!("/api/tenants/acme/flows/{root}/stop"),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{stopped}");
	let q = queue(&s).await;
	assert_eq!(n(&q, "cancelled"), 6, "{q}");
	assert_eq!(
		(
			n(&q, "running"),
			n(&q, "pending"),
			n(&q, "completed"),
			n(&q, "failed")
		),
		(0, 0, 0, 0),
		"{q}"
	);
	for (id, run) in item_runs(&s, &q).await {
		assert_eq!(format!("{:?}", run.control), "Cancelled", "item {id}");
	}
	// Late work on the cancelled Runs and a pass change nothing.
	let w = worker(&s);
	for _ in 0..30 {
		tick(&w).await;
	}
	evaluate(&s).await;
	let after = queue(&s).await;
	assert_eq!(after["cancelled"], 6, "{after}");
	assert_eq!(
		(
			n(&after, "running"),
			n(&after, "pending"),
			n(&after, "completed"),
			n(&after, "failed")
		),
		(0, 0, 0, 0),
		"a stopped queue dispatches nothing and nothing revives: {after}"
	);
}

// ---- #13 #14: the limit control ---------------------------------------------

#[rstest::rstest]
#[tokio::test]
async fn the_limit_control_refuses_a_zero_limit_and_a_missing_or_long_reason(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (s, _) = open_queue(&fixture, 3, None).await;
	for body in [
		json!({"expected_revision":0,"max_concurrency":0,"why_limit":"Protect the quota"}),
		json!({"expected_revision":0,"max_concurrency":2,"why_limit":""}),
		json!({"expected_revision":0,"max_concurrency":2,"why_limit":"x".repeat(501)}),
	] {
		let (status, refused) = put_limit(&s, body.clone()).await;
		assert_eq!(status, 400, "{body}: {refused}");
	}
	assert!(s.card().await["queue_limits"].is_null());
	let (status, ok) = put_limit(
		&s,
		json!({"expected_revision":0,"max_concurrency":2,"why_limit":"x".repeat(500)}),
	)
	.await;
	assert_eq!(status, 200, "{ok}");
}

#[rstest::rstest]
#[tokio::test]
async fn a_document_that_carries_a_limit_is_refused_with_the_rule(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut doc = queue_document(3);
	doc["load_balancing"][0]["scaling"] =
		json!({"mode":"dynamic","max_concurrency":3,"why_limit":"Protect the quota"});
	let script = vec![
		call("goal_propose", json!({"goal": "Process every item."})),
		call("topology_apply", json!({"document": doc.to_string()})),
	];
	let s = Scenario::open(&fixture, false, script).await;
	let w = worker(&s);
	let mut refusal = None;
	for _ in 0..50 {
		let run = aidash_server::database::test_root(async |outside| {
			s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await
		})
		.await
		.unwrap();
		refusal = run
			.context
			.events()
			.map(|event| format!("{event:?}"))
			.find(|event| event.contains("topology_apply") && event.contains("max_concurrency"));
		if refusal.is_some() {
			break;
		}
		tick(&w).await;
	}
	let Some(refusal) = refusal else {
		let run = aidash_server::database::test_root(async |outside| {
			s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await
		})
		.await
		.unwrap();
		let events: Vec<String> = run
			.context
			.events()
			.map(|event| format!("{event:?}").chars().take(300).collect())
			.collect();
		panic!(
			"no topology_apply refusal; phase {:?}, error {:?}, state {:.800}, events {events:#?}",
			run.phase(),
			run.causes,
			format!("{:?}", run.state)
		)
	};
	assert!(
		refusal.contains("A person sets max_concurrency through the queue limit control"),
		"{refusal}"
	);
	assert!(
		s.card().await["work_queues"]
			.as_array()
			.is_none_or(Vec::is_empty)
	);
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_evaluation_revisits_a_busy_card_without_consuming_its_round(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use reinhardt::query::{Expr, ExprTrait as _, Query};

	let (mut s, plan) = open_queue(&fixture, 8, None).await;
	let original = s.thread;
	// Keep the first Card's item Runs out of the worker while setting up
	// the second. Both queues must still have running items at evaluation.
	let mut setup = s
		.runtime
		.store
		.pool
		.begin_elsewhere(&TEST_FIXTURE)
		.await
		.unwrap();
	let held = aidash_server::database::lock_order::scalar_all::<Uuid>(
		&mut *setup,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::All],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
	)
	.await
	.unwrap();
	assert!(!held.is_empty());
	let (status, opened) = common::post(
		&s.app,
		&s.token,
		"/api/threads",
		json!({"request":"Process the second report.",
			"node":aidash_domain::nodes::NodeName::derived("acme"),
			"task_model":{"model":{"id":"model","version":"1.0.0"}}}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	s.thread = serde_json::from_value(opened["id"].clone()).unwrap();
	s.run = aidash_server::database::test_root(async |outside| {
		s.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.thread_id == s.thread)
	.unwrap()
	.id;
	plan.lock().unwrap().conductor = VecDeque::from([
		call("goal_propose", json!({"goal": "Process every item."})),
		call(
			"topology_apply",
			json!({"document": queue_document(8).to_string()}),
		),
		call("work_handoff", json!({"instruction": "Process the item."})),
	]);
	s.advance_until(|run| run.recovery.team_wait).await;
	setup.rollback().await.unwrap();

	// Evaluation walks Card IDs in ascending order. Hold the first one.
	let (first, other) = (original.min(s.thread), original.max(s.thread));
	s.thread = first;
	let before = folded_queue(&s).await.last_evaluated_at;
	let mut holder = s
		.runtime
		.store
		.pool
		.begin_elsewhere(&TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::query_one(
		&mut *holder,
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(first)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		None,
		Query::select()
			.column("id")
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(first)))
			.to_owned(),
	)
	.await
	.unwrap();
	let now = Utc::now() + Span::seconds(5);
	tokio::time::timeout(
		std::time::Duration::from_secs(5),
		work_queue_evaluation_pass(&s.runtime, now),
	)
	.await
	.expect("a busy Card must not hold the evaluation pass")
	.unwrap();
	assert_eq!(folded_queue(&s).await.last_evaluated_at, before);
	s.thread = other;
	assert_eq!(folded_queue(&s).await.last_evaluated_at, Some(now));
	holder.rollback().await.unwrap();
	s.thread = first;
	let retry = now + Span::seconds(5);
	evaluate_at(&s, retry).await;
	assert_eq!(folded_queue(&s).await.last_evaluated_at, Some(retry));
}

/// Compare two revisions with the same scripted upstream and an independent
/// Tenant on the same server and database. The fixed-size queue keeps at least
/// 28 pending items at the initial four-slot limit. The first read is separate
/// so lazy setup cannot dominate the unrelated Tenant's warm p99.
#[rstest::rstest]
#[tokio::test]
#[ignore = "paired performance run on an idle host, see scripts/transaction_trials.py"]
async fn measure_queue_and_unrelated_tenant(#[future(awt)] fixture: common::ApplicationFixture) {
	use std::time::{Duration, Instant};

	let (s, plan) = open_queue(&fixture, 32, Some(8)).await;
	let initial = queue(&s).await;
	assert_eq!((n(&initial, "running"), n(&initial, "pending")), (4, 28));
	let token = common::tenant_token(&s.runtime.store, "observer").await;
	let request = || async {
		let start = Instant::now();
		let (status, body) = common::get(&s.app, &token, "/api/human-requests").await;
		let elapsed = start.elapsed().as_micros();
		assert_eq!(status, 200, "{body}");
		assert_eq!(body["items"], json!([]));
		elapsed
	};
	let first_us = request().await;
	let (finish, mut done) = tokio::sync::oneshot::channel();
	let work = async {
		let start = Instant::now();
		grow_to_eight(&s).await;
		let expanded = queue(&s).await;
		assert_eq!(n(&expanded, "running"), 8);
		let dispatch_us = start.elapsed().as_micros();
		let result = settled(&s, 4).await;
		let elapsed_us = start.elapsed().as_micros();
		finish.send(()).unwrap();
		assert_eq!(n(&result, "failed"), 0);
		assert_eq!(n(&result, "cancelled"), 0);
		let completed = items_in(&result, "completed");
		assert_eq!(completed.len(), 4);
		let state = plan.lock().unwrap();
		for item in &completed {
			assert_eq!(state.work_calls.get(item), Some(&1), "{item}");
		}
		(dispatch_us, elapsed_us, completed.len())
	};
	let observer = async {
		let mut samples = Vec::new();
		loop {
			// Include an outstanding response even if the last completion
			// arrives while that request is blocked.
			samples.push(request().await);
			tokio::select! {
				result = &mut done => {
					result.unwrap();
					return samples;
				}
				_ = tokio::time::sleep(Duration::from_millis(5)) => {}
			}
		}
	};
	let ((dispatch_us, elapsed_us, completed), latencies) =
		tokio::join!(Box::pin(work), Box::pin(observer));
	println!(
		"AIDASH_QUEUE_TRIAL {}",
		json!({
			"items": 32,
			"completed": completed,
			"elapsed_us": elapsed_us,
			"dispatch_us": dispatch_us,
			"observer_first_us": first_us,
			"observer_us": latencies,
		})
	);
}

// Compare PostgreSQL inserting transactions, not just adjacent one-item
// events. The Journal is append-only, so later progress cannot rewrite xmin.
async fn committed_changes(
	s: &Scenario,
	streams: &[Uuid],
) -> Vec<(String, aidash_domain::topology::journal::Event)> {
	use aidash_server::database::native::query;
	use reinhardt::query::{
		Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let sql = Query::select()
		.expr_as(Expr::col("xmin").cast_as("text"), Alias::new("writer"))
		.expr_as(Expr::col("event").cast_as("text"), Alias::new("payload"))
		.from(Alias::new("subnode_journal_events"))
		.and_where(Expr::col("subnode").is_in(streams.iter().copied().map(Expr::value)))
		.order_by(Alias::new("subnode"), Order::Asc)
		.order_by(Alias::new("sequence"), Order::Asc)
		.to_string(PostgresQueryBuilder);
	query(&sql)
		.fetch_all(s.runtime.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap()
		.into_iter()
		.map(|row| {
			let payload: String = row.try_get("payload").unwrap();
			(
				row.try_get("writer").unwrap(),
				serde_json::from_str(&payload).unwrap(),
			)
		})
		.collect()
}

#[rstest::rstest]
#[tokio::test]
async fn two_plan_queues_share_one_start_then_fill_without_an_evaluation(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_domain::topology::journal::Change;
	use aidash_server::authorization::services::execution::StepAuthority;
	use std::collections::BTreeSet;
	let s = Scenario::open(
		&fixture,
		false,
		vec![call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Which batches?"}),
		)],
	)
	.await;
	let run = s.until(RunPhase::Waiting).await;
	let f = &s.runtime;
	let authority = test_root(async |outside| StepAuthority::begin(outside, f, &run).await)
		.await
		.unwrap();
	authority
		.team_call(
			f,
			&run,
			"goal_propose",
			json!({"goal":"Process both batches."}),
			"goal",
		)
		.await
		.unwrap();
	let append = |id: &str| {
		json!({"operation":"append","task":{
			"id":id,"deliverable":format!("Processed {id} batch"),"completion_criteria":"Every item is processed.",
			"topology":queue_document(2),"dependencies":[]
		}})
	};
	let plan = json!({"revision":0,"operations":[append("north"), append("south")]});
	let input = json!({"document":plan.to_string()});
	let first = authority
		.task_plan_call(f, &run, "task_plan_apply", input.clone(), "both")
		.await
		.unwrap();
	assert_eq!(first["violations"], json!([]), "{first}");
	let card = s.card().await;
	let streams = ["north", "south"]
		.map(|id| serde_json::from_value::<Uuid>(card["task_plan"]["cards"][id].clone()).unwrap());
	assert_ne!(streams[0], streams[1]);
	let events = committed_changes(&s, &streams).await;
	let mut waves = Vec::new();
	let mut starts = Vec::new();
	let mut bindings = Vec::new();
	for (tx, event) in &events {
		match &event.change {
			Change::Enqueued { items, .. } => {
				assert_eq!(items.len(), 2);
				waves.push(tx);
			}
			Change::ItemDispatched { .. } | Change::Readmitted { .. } => starts.push(tx),
			Change::ItemParticipantBound { .. } => bindings.push(tx),
			Change::Evaluated { .. } => panic!("continuation consumed a scaling round"),
			_ => {}
		}
	}
	assert_eq!(waves.len(), 2);
	assert_eq!(
		waves[0], waves[1],
		"the whole plan must be accepted together"
	);
	assert_eq!(starts.len(), 4, "fill both queues before the first sweep");
	assert_eq!(
		starts.iter().copied().collect::<BTreeSet<_>>().len(),
		4,
		"one Item per transaction across all plan entries"
	);
	assert!(
		starts.contains(&waves[0]),
		"acceptance includes the first eligible start"
	);
	assert_eq!(bindings, starts, "each Reader commits with its Item");
	let replay = authority
		.task_plan_call(f, &run, "task_plan_apply", input, "both")
		.await
		.unwrap();
	assert_eq!(replay, first);
	assert_eq!(committed_changes(&s, &streams).await.len(), events.len());
}

// Boards cannot cross a queue boundary. Each reader has its own incoming
// link, while the three-way review stays entirely inside the item.
fn two_reader_document() -> Value {
	json!({
		"participants":[
			{"id":"feeder","agent":"research@1.0.0","why":"Submit pages"},
			{"id":"left","agent":"research@1.0.0","why":"Read each page"},
			{"id":"right","agent":"research@1.0.0","why":"Read independently"},
			{"id":"merger","agent":"research@1.0.0","why":"Combine both readings"},
			{"id":"collector","agent":"research@1.0.0","why":"Collect the reviewed pages"}
		],
		"threads":[
			{"id":"feed-left","participants":["feeder","left"],"writers":["feeder"],"pass":[["feeder","left"]],"ask":[],"why":"Give the original to the left reader"},
			{"id":"feed-right","participants":["feeder","right"],"writers":["feeder"],"pass":[["feeder","right"]],"ask":[],"why":"Give the original to the right reader"},
			{"id":"review","wake":"named","participants":["left","right","merger"],"writers":["left","right","merger"],"pass":[["left","merger"],["right","merger"]],"ask":[],"why":"Merge readings for the same page"},
			{"id":"result","participants":["merger","collector"],"writers":["merger","collector"],"pass":[["merger","collector"]],"ask":[],"why":"Send the result"}
		],
		"load_balancing":[{"queue":QUEUE,"members":["left","right","merger"],"completion_criteria":"Merge both readings.","why":"Isolate review per page"}],
		"entry_points":["feeder"],"exit_points":["collector"],"why_entry_exit":"Submit pages and collect reviews"
	})
}

async fn open_reader_queue(
	fixture: &common::ApplicationFixture,
	required: bool,
) -> (Scenario, Run) {
	let mut doc = two_reader_document();
	if required {
		doc["load_balancing"][0]["acceptance"] = json!({"recipients":["collector"]});
	}
	let (s, _) = open_queue_with(fixture, doc, None, Plan::default()).await;
	let history = committed_changes(&s, &[s.thread])
		.await
		.into_iter()
		.map(|(_, e)| e)
		.collect::<Vec<_>>();
	let feeder_id = aidash_domain::topology::journal::fold(&history)
		.unwrap()
		.members["feeder"]
		.run
		.unwrap();
	let feeder = aidash_server::database::test_root(async |outside| {
		s.runtime.store.run(outside, &TEST_FIXTURE, feeder_id).await
	})
	.await
	.unwrap();
	(s, feeder)
}

async fn hold_reader(s: &Scenario, reader: Uuid) -> aidash_server::database::native::Transaction {
	use reinhardt::query::{Alias, Expr, ExprTrait, Query};
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let mut holder = s.runtime.store.pool.begin_elsewhere(&scope).await.unwrap();
	aidash_server::database::lock_order::query_one(
		&mut *holder,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(reader)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(reader)))
			.to_owned(),
	)
	.await
	.unwrap();
	holder
}

#[rstest::rstest]
#[case::resume_then_start(false)]
#[case::lowered_ceiling(true)]
#[tokio::test]
async fn a_final_wave_replays_its_own_receipt_after_resuming_an_earlier_page(
	#[case] lower: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_domain::topology::journal::Change;
	use aidash_server::authorization::services::execution::{
		StepAuthority, testing::stage_queue_correction,
	};
	use aidash_server::database::native::query_scalar;
	use reinhardt::query::{
		Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let (s, feeder) = open_reader_queue(&fixture, false).await;
	let f = &s.runtime;
	let store = &f.store;
	let authority = test_root(async |outside| StepAuthority::begin(outside, f, &feeder).await)
		.await
		.unwrap();
	let wave = |id: &str, last: bool| json!({"queue":QUEUE,"wave":"same name","final":last,"items":[{"item_id":id,"instruction":format!("Read {id}")}]});
	let first = authority
		.team_call(f, &feeder, "queue_enqueue", wave("p1", false), "first")
		.await
		.unwrap();
	assert_eq!(first["dispatched"], 1, "{first}");
	let p1 = folded_queue(&s).await;
	let task = p1.state.items["p1"].child_task_id.unwrap();
	assert_eq!(first["child_tasks"], json!([task]));
	let readers = &p1.executions["p1"].participants;
	assert_eq!(readers.len(), 2, "the merger must wait for both readers");
	let left = readers["left"].run.unwrap();
	let right = readers["right"].run.unwrap();
	// Grow the one-page initial window through the real evaluator.
	quiet_minute(&s).await;
	assert_eq!(folded_queue(&s).await.state.scaler.effective_limit(), 2);
	stage_queue_correction(f, s.thread, QUEUE, "p1")
		.await
		.unwrap();
	if lower {
		let (code, body) = put_limit(
			&s,
			json!({"expected_revision":0,"max_concurrency":1,"why_limit":"Only one available reader pair"}),
		)
		.await;
		assert_eq!(code, 200, "{body}");
	}
	let before = committed_changes(&s, &[s.thread]).await;
	let holder = hold_reader(&s, right).await;
	let input = wave("p2", true);
	let submit = || authority.team_call(f, &feeder, "queue_enqueue", input.clone(), "second");
	let error = tokio::time::timeout(std::time::Duration::from_secs(10), submit())
		.await
		.expect("acceptance waited for the second reader")
		.unwrap_err();
	assert!(error.has_database_code("55P03"), "{error:?}");
	holder.rollback().await.unwrap();
	assert_eq!(committed_changes(&s, &[s.thread]).await.len(), before.len());
	let rolled_back = folded_queue(&s).await;
	assert!(!rolled_back.state.items.contains_key("p2"));
	assert!(rolled_back.state.items["p1"].awaiting_correction);
	for id in [left, right] {
		assert!(
			!test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, id).await)
				.await
				.unwrap()
				.iter()
				.any(|i| i.content.contains("Correct p1 for"))
		);
	}
	let receipt = submit().await.unwrap();
	assert_eq!(receipt["enqueued"], 1, "{receipt}");
	assert_eq!(receipt["dispatched"], 0, "{receipt}");
	assert_eq!(receipt["child_tasks"], json!([]));
	assert_eq!(receipt["team_wait"], true);
	assert_ne!(first["wave"], receipt["wave"]);
	let live = folded_queue(&s).await;
	assert_eq!(live.state.items["p1"].child_task_id, Some(task));
	assert_eq!(live.state.items["p1"].attempts, 1);
	assert_eq!(live.state.running_count(), if lower { 1 } else { 2 });
	assert_eq!(live.state.items["p2"].attempts, u32::from(!lower));
	assert_eq!(live.state.items["p2"].child_task_id.is_some(), !lower);
	let events = committed_changes(&s, &[s.thread]).await;
	let changes = &events[before.len()..];
	let accepted = changes
		.iter()
		.find(|(_, e)| matches!(&e.change,Change::Enqueued{items,..} if items[0].item_id == "p2"))
		.unwrap();
	let resumed = changes
		.iter()
		.find(|(_, e)| matches!(&e.change,Change::Readmitted{item,..} if item=="p1"))
		.unwrap();
	assert_eq!(accepted.0, resumed.0);
	if !lower {
		let later = changes
			.iter()
			.find(|(_, e)| matches!(&e.change,Change::ItemDispatched{item,..} if item=="p2"))
			.unwrap();
		assert_ne!(later.0, resumed.0);
	}
	assert_eq!(submit().await.unwrap(), receipt);
	assert_eq!(committed_changes(&s, &[s.thread]).await.len(), events.len());
	for (reader, id) in [("left", left), ("right", right)] {
		let expected = format!("Correct p1 for {reader}");
		assert_eq!(
			test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, id).await)
				.await
				.unwrap()
				.iter()
				.filter(|i| i.content.contains(&expected))
				.count(),
			1
		);
	}
	let sql = Query::select()
		.expr(Expr::col("data").cast_as("text"))
		.from(Alias::new("events"))
		.and_where(Expr::col("thread_id").eq(Expr::value(s.thread)))
		.and_where(Expr::col("kind").eq("work_queue.enqueued"))
		.order_by(Alias::new("sequence"), Order::Asc)
		.to_string(PostgresQueryBuilder);
	let rows: Vec<String> = query_scalar(&sql)
		.scalar_all(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	assert_eq!(rows.len(), 2);
	let event: Value = serde_json::from_str(&rows[1]).unwrap();
	assert_eq!(event["wave"], receipt["wave"]);
	assert_eq!(event["dispatched"], 0);
}

#[rstest::rstest]
#[tokio::test]
async fn growth_survives_a_busy_first_reader_and_rechecks_the_limit_after_two_starts(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_domain::topology::journal::Change;
	use aidash_server::authorization::services::execution::{
		StepAuthority, testing::stage_queue_correction,
	};
	let (s, feeder) = open_reader_queue(&fixture, true).await;
	let f = &s.runtime;
	let authority = test_root(async |outside| StepAuthority::begin(outside, f, &feeder).await)
		.await
		.unwrap();
	let wave = |ids: &[&str]| {
		let items = ids
			.iter()
			.map(|id| json!({"item_id":id, "instruction":format!("Review {id}")}))
			.collect::<Vec<_>>();
		json!({"queue":QUEUE,"items":items})
	};
	let receipt = authority
		.team_call(
			f,
			&feeder,
			"queue_enqueue",
			wave(&["p1", "p2", "p3", "p4", "p5"]),
			"pages",
		)
		.await
		.unwrap();
	assert_eq!(receipt["dispatched"], 1, "{receipt}");
	let initial = folded_queue(&s).await;
	assert_eq!(initial.state.running_count(), 4);
	// The active attempts retain their Reader Tasks. Three smaller IDs
	// fill the freed slots ahead of these replies, leaving a full window.
	for id in ["p1", "p2", "p3"] {
		stage_queue_correction(f, s.thread, QUEUE, id)
			.await
			.unwrap();
	}
	let earlier = authority
		.team_call(
			f,
			&feeder,
			"queue_enqueue",
			wave(&["a", "b", "c"]),
			"earlier",
		)
		.await
		.unwrap();
	assert_eq!(earlier["dispatched"], 1, "{earlier}");
	let start = Utc::now();
	for tick in 0..12 {
		evaluate_at(&s, start + Span::seconds(5 * tick)).await;
	}
	let full = folded_queue(&s).await;
	assert_eq!(full.state.running_count(), 4);
	assert_eq!(full.state.scaler.effective_limit(), 4);
	for id in ["p1", "p2", "p3"] {
		assert!(full.state.items[id].awaiting_correction);
	}
	let before = committed_changes(&s, &[s.thread]).await.len();
	let reader = |id: &str| initial.executions[id].participants["right"].run.unwrap();
	// Do not refresh Run timestamps while this row is held. The last
	// refresh was five simulated seconds ago, within the scheduling grace.
	let growth = start + Span::seconds(60);
	let evaluate_growth = || async {
		tokio::time::timeout(
			std::time::Duration::from_secs(10),
			work_queue_evaluation_pass(f, growth),
		)
		.await
		.expect("the sweep waited on a Reader")
		.unwrap();
	};
	let first = hold_reader(&s, reader("p1")).await;
	evaluate_growth().await;
	first.rollback().await.unwrap();
	let scaled = folded_queue(&s).await;
	assert_eq!(scaled.state.scaler.effective_limit(), 8);
	assert_eq!(scaled.state.running_count(), 4);
	assert!(scaled.state.items["p1"].awaiting_correction);

	// Resume the same evaluation timestamp. The next interruption should
	// roll back only p3, even though p1 and p2 ran in this activation.
	let third = hold_reader(&s, reader("p3")).await;
	evaluate_growth().await;
	third.rollback().await.unwrap();
	let resumed = folded_queue(&s).await;
	assert_eq!(resumed.state.running_count(), 6);
	let (code, body) = put_limit(
		&s,
		json!({
			"expected_revision":0, "max_concurrency":6, "why_limit":"Six review pairs are available"
		}),
	)
	.await;
	assert_eq!(code, 200, "{body}");
	evaluate_growth().await;
	let limited = folded_queue(&s).await;
	assert_eq!(limited.state.scaler.effective_limit(), 6);
	assert_eq!(limited.state.running_count(), 6);
	assert!(limited.state.items["p3"].awaiting_correction);
	assert_eq!(limited.state.items["p5"].attempts, 0);
	assert!(limited.state.items["p5"].child_task_id.is_none());
	for (id, expected) in [("p1", 1), ("p2", 1), ("p3", 0)] {
		assert_eq!(limited.state.items[id].attempts, 1);
		assert_eq!(
			limited.state.items[id].child_task_id,
			initial.state.items[id].child_task_id
		);
		for recipient in ["left", "right"] {
			let run = initial.executions[id].participants[recipient].run.unwrap();
			let notice = format!("Correct {id} for {recipient}");
			let inputs =
				test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run).await)
					.await
					.unwrap();
			assert_eq!(
				inputs
					.iter()
					.filter(|i| i.content.contains(&notice))
					.count(),
				expected,
				"{id} {recipient}"
			);
		}
	}
	let events = committed_changes(&s, &[s.thread]).await;
	let mut evaluations = Vec::new();
	let mut starts = Vec::new();
	for (tx, event) in &events[before..] {
		match &event.change {
			Change::Evaluated { .. } => evaluations.push(tx),
			Change::Readmitted { item, .. } => starts.push((tx, item.as_str())),
			Change::ItemDispatched { .. } => panic!("a fresh Item skipped a pending reply"),
			_ => {}
		}
	}
	assert_eq!(
		evaluations.len(),
		1,
		"the scale-up was observed more than once"
	);
	assert_eq!(starts.len(), 2);
	assert_eq!((starts[0].1, starts[1].1), ("p1", "p2"));
	assert_ne!(starts[0].0, starts[1].0);
	assert!(starts.iter().all(|(tx, _)| *tx != evaluations[0]));
}

#[rstest::rstest]
#[tokio::test]
async fn an_interrupted_handoff_recovers_both_source_queues_until_team_stop(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_domain::topology::journal::{Change, fold};
	use aidash_server::authorization::services::execution::StepAuthority;
	let s = Scenario::open(
		&fixture,
		false,
		vec![call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Review which reports?"}),
		)],
	)
	.await;
	let run = s.until(RunPhase::Waiting).await;
	let f = &s.runtime;
	let authority = test_root(async |outside| StepAuthority::begin(outside, f, &run).await)
		.await
		.unwrap();
	authority
		.team_call(
			f,
			&run,
			"goal_propose",
			json!({"goal":"Review all reports."}),
			"goal",
		)
		.await
		.unwrap();
	let mut doc = queue_document(5);
	doc["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"reviewer","agent":"research@1.0.0","why":"Review a second batch"}));
	doc["threads"].as_array_mut().unwrap().extend([
		json!({"id":"second-exit","participants":["reviewer","boundary"],"writers":["reviewer","boundary"],"ask":[],"pass":[["reviewer","boundary"]],"why":"Report the second result."}),
		json!({"id":"second-entry","participants":["reviewer","boundary"],"writers":["reviewer","boundary"],"ask":[],"pass":[["boundary","reviewer"]],"back":[{"pair":["boundary","reviewer"],"rounds":1}],"why":"Request a second review."})
	]);
	let mut second = doc["load_balancing"][0].clone();
	second["queue"] = json!("second");
	second["members"] = json!(["reviewer"]);
	doc["load_balancing"].as_array_mut().unwrap().push(second);
	doc["entry_points"] = json!(["worker", "reviewer"]);
	let applied = authority
		.team_call(
			f,
			&run,
			"topology_apply",
			json!({"document":doc.to_string()}),
			"apply",
		)
		.await
		.unwrap();
	assert!(applied["revision"].is_number(), "{applied}");
	let input = json!({"instruction":"Review these batches."});
	let first = authority
		.interrupted_source_handoff(f, &run, input.clone(), "reports")
		.await
		.unwrap();
	assert_eq!(first["team_wait"], true);
	assert_eq!(first["team_tasks"].as_array().unwrap().len(), 2, "{first}");
	assert_eq!(
		first["team_wait_tasks"].as_array().unwrap().len(),
		1,
		"{first}"
	);
	let initial = committed_changes(&s, &[s.thread]).await;
	let waves = initial
		.iter()
		.filter_map(|(tx, e)| matches!(&e.change, Change::Enqueued { .. }).then_some(tx))
		.collect::<Vec<_>>();
	let starts = initial
		.iter()
		.filter_map(|(tx, e)| matches!(&e.change, Change::ItemDispatched { .. }).then_some(tx))
		.collect::<Vec<_>>();
	assert_eq!(waves.len(), 2);
	assert_eq!(waves[0], waves[1]);
	assert_eq!(
		starts,
		[waves[0]],
		"accept both waves with exactly one start"
	);
	// No follow-up tool call or second handoff. The durable projections
	// alone must select the Card on a normal sweep.
	evaluate(&s).await;
	let history = committed_changes(&s, &[s.thread]).await;
	let events = history.iter().map(|(_, e)| e.clone()).collect::<Vec<_>>();
	let live = fold(&events).unwrap();
	for name in [QUEUE, "second"] {
		let q = &live.queues[name].state;
		assert_eq!(q.running_count(), 4);
		assert_eq!(q.items["i05"].attempts, 0);
	}
	let replay = authority
		.team_call(f, &run, "work_handoff", input, "reports")
		.await
		.unwrap();
	assert_eq!(replay, first);
	assert_eq!(
		committed_changes(&s, &[s.thread]).await.len(),
		history.len()
	);
	let stopped = authority
		.team_stop(f, &run, "Cancel the remaining reviews.", "cancel")
		.await
		.unwrap();
	assert_eq!(stopped["stopped"], true, "{stopped}");
	evaluate(&s).await;
	let after = committed_changes(&s, &[s.thread]).await;
	assert!(!after[history.len()..].iter().any(|(_, e)| matches!(
		&e.change,
		Change::ItemDispatched { .. } | Change::Readmitted { .. }
	)));
	let events = after.into_iter().map(|(_, e)| e).collect::<Vec<_>>();
	let ended = fold(&events).unwrap();
	for name in [QUEUE, "second"] {
		let q = &ended.queues[name].state;
		assert_eq!(q.running_count(), 0);
		assert!(q.items.values().all(|item| item.status.is_terminal()));
		assert_eq!(q.items["i05"].attempts, 0);
	}
}

#[rstest::rstest]
#[case::pressure("unschedulable", false)]
#[case::placement_backoff("backoff", true)]
#[tokio::test]
async fn enqueue_rechecks_live_capacity_without_reclaiming_an_existing_slot(
	#[case] kind: &str,
	#[case] may_start: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_domain::topology::journal::Change;
	use aidash_server::authorization::services::execution::StepAuthority;
	let (s, feeder) = open_reader_queue(&fixture, false).await;
	let f = &s.runtime;
	let authority = test_root(async |outside| StepAuthority::begin(outside, f, &feeder).await)
		.await
		.unwrap();
	let page = |id: &str| json!({"queue":QUEUE, "items":[{"item_id":id,"instruction":format!("Read {id}")}]});
	authority
		.team_call(f, &feeder, "queue_enqueue", page("p1"), "one")
		.await
		.unwrap();
	quiet_minute(&s).await;
	let original = folded_queue(&s).await;
	assert_eq!(original.state.scaler.effective_limit(), 2);
	let participant = &original.executions["p1"].participants["left"];
	pod_capacity_wait(&s, participant.task, kind).await;
	let before = committed_changes(&s, &[s.thread]).await.len();
	let result = authority
		.team_call(f, &feeder, "queue_enqueue", page("p2"), "two")
		.await
		.unwrap();
	assert_eq!(result["enqueued"], 1, "{result}");
	assert_eq!(result["dispatched"], u32::from(may_start), "{result}");
	let current = folded_queue(&s).await;
	assert_eq!(
		current.state.items["p1"].child_task_id,
		original.state.items["p1"].child_task_id
	);
	assert_eq!(
		current.executions["p1"].participants["left"].run,
		participant.run
	);
	assert_eq!(current.state.items["p1"].attempts, 1);
	assert_eq!(current.state.items["p2"].attempts, u32::from(may_start));
	assert_eq!(current.state.running_count(), if may_start { 2 } else { 1 });
	let history = committed_changes(&s, &[s.thread]).await;
	assert!(!history[before..].iter().any(|(_, e)| matches!(
		&e.change,
		Change::Readmitted { .. } | Change::Evaluated { .. }
	)));
}

// ADR 0116 requires PostgreSQL version checks even on a cache hit. Keep
// independent bounds on those checks and the queries that fetch event data.
fn journal_reads(sql: &[String]) -> (usize, usize) {
	let mut heads = 0;
	let mut events = 0;
	for statement in sql.iter().filter(|q| q.contains("subnode_journal_events")) {
		if statement.contains("committed_sequence") {
			heads += 1;
		} else {
			events += 1;
		}
	}
	(heads, events)
}

// Both entry points must reconstruct a cold plan without reading the same
// Subnode history again for each field. Include the size reported in #1671.
#[rstest::rstest]
#[case::small(1, 1, false)]
#[case::many_tool_first(9, 215, true)]
#[case::many_api_first(9, 215, false)]
#[tokio::test]
async fn first_plan_read_fetches_the_journals_once(
	#[case] entries: usize,
	#[case] items: usize,
	#[case] tool_first: bool,
	#[future(awt)]
	// Keep the authenticated HTTP handler on the SQL recorder's thread.
	#[from(common::direct_application)]
	fixture: common::ApplicationFixture,
) {
	use crate::statements::recorded;
	use aidash_server::authorization::services::execution::StepAuthority;

	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Process all batches."})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which report?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let operations: Vec<_> = (0..entries)
		.map(|i| {
			let count = items / entries + usize::from(i < items % entries);
			json!({"operation":"append","task":{
				"id":format!("batch-{i}"),"deliverable":format!("Processed batch {i}"),
				"completion_criteria":"Every item is processed.",
				"topology":queue_document(count),"dependencies":[]
			}})
		})
		.collect();
	let plan = json!({"revision":0,"operations":operations});
	let applied = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":plan.to_string()}),
			"start-batches",
		)
		.await
		.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");

	let mut counts = Vec::new();
	for tool in [tool_first, !tool_first] {
		let start = std::time::Instant::now();
		let (read, statements) = if tool {
			let (result, statements) = recorded(authority.task_plan_call(
				&scenario.runtime,
				&root,
				"task_plan_read",
				json!({}),
				"read-batches",
			))
			.await;
			(result.unwrap(), statements)
		} else {
			let (mut card, statements) = recorded(scenario.card()).await;
			(card["task_plan"].take(), statements)
		};
		let (heads, journals) = journal_reads(&statements);
		eprintln!(
			"plan entries={entries} items={items} tool={tool} sql={} heads={heads} journals={journals} elapsed={:?}",
			statements.len(),
			start.elapsed()
		);
		let activity = read["activity"].as_array().expect("plan activity");
		assert_eq!(activity.len(), entries);
		let mut total = 0;
		for task in activity {
			let name = task["task"].as_str().unwrap();
			let entry = &read["plan"]["entries"][name];
			assert_eq!(entry["execution"], "running");
			assert!(!entry["members"].as_array().unwrap().is_empty(), "{entry}");
			for field in ["left", "running", "done"] {
				total += task["queue"][field].as_u64().unwrap();
			}
		}
		assert_eq!(total, items as u64);
		counts.push((tool, heads, journals, statements.len()));
	}
	for (tool, heads, journals, statements) in counts {
		// One batch plus the root team's independent Card read.
		let journal_limit = if tool { 2 } else { 3 };
		assert!(
			(1..=journal_limit).contains(&heads),
			"tool={tool} head checks={heads}"
		);
		assert!(
			journals <= journal_limit && (tool != tool_first || journals > 0),
			"tool={tool} journal reads={journals}"
		);
		// On this fixture the API issued 331 / 1379 statements and the
		// execution lease plus tool issued 690 / 1746. Allow headroom for
		// unrelated policy checks while guarding the full read.
		let limit = match (entries, tool) {
			(1, false) => 400,
			(1, true) => 800,
			(_, false) => 1600,
			(_, true) => 2000,
		};
		assert!(statements <= limit, "tool={tool} SQL count={statements}");
	}
}

/// Topology document with `count` local Participants (without queue items) so
/// Task Plan reads evaluate member disclosure across every Participant.
fn team_document(count: usize) -> Value {
	let participants: Vec<Value> = (0..count)
		.map(
			|i| json!({"id": format!("p{i}"), "agent": "research@1.0.0", "why": format!("Participant {i}")}),
		)
		.collect();
	let mut threads = Vec::new();
	for i in 1..count {
		let prev = format!("p{}", i - 1);
		let curr = format!("p{i}");
		threads.push(json!({
			"id": format!("hop-{i}"),
			"participants": [prev, curr],
			"writers": [prev, curr],
			"ask": [],
			"pass": [[prev, curr]],
			"why": format!("Handoff {i}"),
		}));
	}
	let exit = format!("p{}", count - 1);
	json!({
		"participants": participants,
		"threads": threads,
		"entry_points": ["p0"],
		"exit_points": [exit],
		"why_entry_exit": "Measure Participant and upstream provenance reuse"
	})
}

struct UpstreamSource {
	run_id: Uuid,
	thread_id: Uuid,
	message_id: Uuid,
	file_id: Uuid,
}

/// Deliver a record to `run` before the fixture records that it read it. The product records no
/// read without a delivery, and an undelivered read hides the Run from everyone (ADR 0221).
async fn deliver_read(driver: &sqlx::PgPool, run: Uuid, thread: Uuid, kind: &str, id: Uuid) {
	sqlx::query(
		"INSERT INTO authorization_run_inputs (run_id,tenant,thread_id,resource_kind,resource_id,walk,created_at) \
		 VALUES ($1,'acme',$2,$3,$4,'producer',now()) ON CONFLICT DO NOTHING",
	)
	.bind(run)
	.bind(thread)
	.bind(kind)
	.bind(id)
	.execute(driver)
	.await
	.unwrap();
}

async fn insert_upstream_source(
	s: &Scenario,
	root: &Run,
	thread_id: Uuid,
	owner_subject: &str,
	with_drive_and_binding: bool,
) -> UpstreamSource {
	let driver = s.runtime.store.pool.fixture_driver();
	let node: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
		.bind(thread_id)
		.fetch_one(driver)
		.await
		.unwrap();
	let parent_id: Option<Uuid> = sqlx::query_scalar(
		"SELECT id FROM tasks WHERE thread_id = $1 AND parent_id IS NULL LIMIT 1",
	)
	.bind(thread_id)
	.fetch_optional(driver)
	.await
	.unwrap();
	let task_id = Uuid::new_v4();
	let run_id = Uuid::new_v4();
	let message_id = Uuid::new_v4();
	let file_id = Uuid::new_v4();
	let mut seed = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *seed,
		aidash_server::database::lock_order::LockResource::Tasks,
		aidash_server::database::lock_order::LockKey::Uuid(task_id),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"thread_id",
					"parent_id",
					"title",
					"description",
					"status",
					"revision",
					"created_by",
				])
				.values_panic([
					reinhardt::query::Expr::value(task_id),
					reinhardt::query::Expr::value("acme"),
					reinhardt::query::Expr::value(thread_id),
					reinhardt::query::Expr::value(parent_id),
					reinhardt::query::Expr::value("Upstream"),
					reinhardt::query::Expr::value("Source Task"),
					reinhardt::query::Expr::value("COMPLETED"),
					reinhardt::query::Expr::value(1_i64),
					reinhardt::query::Expr::value(owner_subject),
				]);
		},
	)
	.await
	.unwrap();
	let binding = if with_drive_and_binding {
		json!({"binding_snapshot": {
			"schema_version": 1,
			"agent": {
				"registry_deployment": root.home_node.rsplit('/').nth(1).unwrap_or("aidash://local"),
				"id": "research",
				"version": "1.0.0"
			},
			"remote": false,
			"bindings": [],
			"definitions": [],
			"agent_plugins": []
		}})
	} else {
		json!({})
	};
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *seed,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run_id),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"pending",
					"context",
					"revision",
				])
				.values_panic([
					reinhardt::query::Expr::value(run_id),
					reinhardt::query::Expr::value("acme"),
					reinhardt::query::Expr::value(task_id),
					reinhardt::query::Expr::value(thread_id),
					reinhardt::query::Expr::value(root.node.as_str()),
					reinhardt::query::Expr::value(&root.home_node),
					reinhardt::query::Expr::value("research"),
					reinhardt::query::Expr::value("1.0.0"),
					reinhardt::query::Expr::value("COMPLETED"),
					reinhardt::query::Expr::value(json!(null)),
					reinhardt::query::Expr::value(binding),
					reinhardt::query::Expr::value(1_i64),
				]);
		},
	)
	.await
	.unwrap();
	seed.commit().await.unwrap();
	sqlx::query(
		"INSERT INTO messages (id,tenant,thread_id,sender,content,idempotency_key,run_id) \
		 VALUES ($1,'acme',$2,$3,'Upstream evidence',$4,$5)",
	)
	.bind(message_id)
	.bind(thread_id)
	.bind(owner_subject)
	.bind(format!("upstream-msg:{message_id}"))
	.bind(run_id)
	.execute(driver)
	.await
	.unwrap();
	deliver_read(driver, run_id, thread_id, "message", message_id).await;
	sqlx::query(
		"INSERT INTO authorization_run_reads (run_id,tenant,thread_id,resource_kind,resource_id) \
		 VALUES ($1,'acme',$2,'message',$3)",
	)
	.bind(run_id)
	.bind(thread_id)
	.bind(message_id)
	.execute(driver)
	.await
	.unwrap();
	if with_drive_and_binding {
		let existing: Option<(Uuid, i64)> =
			sqlx::query_as("SELECT id, head FROM drives WHERE node = $1")
				.bind(&node)
				.fetch_optional(driver)
				.await
				.unwrap();
		let (drive_id, version) = match existing {
			Some((id, head)) => {
				let next = head + 1;
				sqlx::query("UPDATE drives SET closed = false, head = $2 WHERE id = $1")
					.bind(id)
					.bind(next)
					.execute(driver)
					.await
					.unwrap();
				(id, next)
			}
			None => {
				let id = Uuid::new_v4();
				sqlx::query(
					"INSERT INTO drives (id,tenant,node,closed,head) VALUES ($1,'acme',$2,false,1)",
				)
				.bind(id)
				.bind(&node)
				.execute(driver)
				.await
				.unwrap();
				(id, 1)
			}
		};
		sqlx::query(
			"INSERT INTO drive_versions (id,tenant,drive_id,version,author,created_at,change_count,task_id,run_id) \
			 VALUES ($1,'acme',$2,$3,$4,clock_timestamp(),1,$5,$6)",
		)
		.bind(Uuid::new_v4())
		.bind(drive_id)
		.bind(version)
		.bind(owner_subject)
		.bind(task_id)
		.bind(run_id)
		.execute(driver)
		.await
		.unwrap();
		let digest = "a".repeat(64);
		sqlx::query(
			"INSERT INTO core_blobs (tenant,digest,size,storage_generation) VALUES ('acme',$1,4,1) ON CONFLICT DO NOTHING",
		)
		.bind(&digest)
		.execute(driver)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO drive_entries \
			 (id,tenant,drive_id,path,digest,size,media_type,added_in_version,indexed) \
			 VALUES ($1,'acme',$2,$3,$4,4,'text/plain',$5,false)",
		)
		.bind(file_id)
		.bind(drive_id)
		.bind(format!("file-{file_id}.txt"))
		.bind(&digest)
		.bind(version)
		.execute(driver)
		.await
		.unwrap();
		deliver_read(driver, run_id, thread_id, "drive_file", file_id).await;
		sqlx::query(
			"INSERT INTO drive_run_reads (id,tenant,thread_id,run_id,entry_id) VALUES ($1,'acme',$2,$3,$4)",
		)
		.bind(Uuid::new_v4())
		.bind(thread_id)
		.bind(run_id)
		.bind(file_id)
		.execute(driver)
		.await
		.unwrap();
	}
	UpstreamSource {
		run_id,
		thread_id,
		message_id,
		file_id,
	}
}

async fn ensure_member_run(
	pool: &aidash_server::database::native::Pool,
	root_node: &str,
	root_home: &str,
	task_id: Uuid,
	thread_id: Uuid,
) -> Uuid {
	if let Some(existing) =
		sqlx::query_scalar::<_, Uuid>("SELECT id FROM task_executions WHERE task_id = $1 LIMIT 1")
			.bind(task_id)
			.fetch_optional(pool.fixture_driver())
			.await
			.unwrap()
	{
		return existing;
	}
	let member_run = Uuid::new_v4();
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(member_run),
		None,
		|insert| {
			insert
				.columns([
					"id",
					"tenant",
					"task_id",
					"thread_id",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"phase",
					"pending",
					"revision",
				])
				.values_panic([
					reinhardt::query::Expr::value(member_run),
					reinhardt::query::Expr::value("acme"),
					reinhardt::query::Expr::value(task_id),
					reinhardt::query::Expr::value(thread_id),
					reinhardt::query::Expr::value(root_node),
					reinhardt::query::Expr::value(root_home),
					reinhardt::query::Expr::value("research"),
					reinhardt::query::Expr::value("1.0.0"),
					reinhardt::query::Expr::value("COMPLETED"),
					reinhardt::query::Expr::value(json!(null)),
					reinhardt::query::Expr::value(1_i64),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	member_run
}

async fn attach_member_upstream(
	s: &Scenario,
	root: &Run,
	member_task_id: Uuid,
	member_thread_id: Uuid,
	upstream: &UpstreamSource,
) -> Uuid {
	let driver = s.runtime.store.pool.fixture_driver();
	let member_run = ensure_member_run(
		&s.runtime.store.pool,
		root.node.as_str(),
		&root.home_node,
		member_task_id,
		member_thread_id,
	)
	.await;
	sqlx::query(
		"INSERT INTO authorization_run_outputs (run_id,tenant,thread_id,resource_kind,resource_id) \
		 VALUES ($1,'acme',$2,'task',$3) ON CONFLICT DO NOTHING",
	)
	.bind(member_run)
	.bind(member_thread_id)
	.bind(member_task_id)
	.execute(driver)
	.await
	.unwrap();
	deliver_read(
		driver,
		member_run,
		upstream.thread_id,
		"run",
		upstream.run_id,
	)
	.await;
	sqlx::query(
		"INSERT INTO authorization_run_reads (run_id,tenant,thread_id,resource_kind,resource_id) \
		 VALUES ($1,'acme',$2,'run',$3)",
	)
	.bind(member_run)
	.bind(upstream.thread_id)
	.bind(upstream.run_id)
	.execute(driver)
	.await
	.unwrap();
	member_run
}

async fn setup_plan_scenario(
	fixture: common::ApplicationFixture,
	participants: usize,
) -> (
	Scenario,
	Run,
	aidash_server::authorization::services::execution::StepAuthority,
	Uuid,
	Vec<(Uuid, Uuid)>,
) {
	use aidash_server::authorization::services::execution::StepAuthority;
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Verify task plan reads."})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Ready?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let plan = json!({
		"revision": 0,
		"operations": [{
			"operation": "append",
			"task": {
				"id": "team-task",
				"deliverable": "Team deliverable",
				"completion_criteria": "All participants checked.",
				"topology": team_document(participants),
				"dependencies": []
			}
		}]
	});
	let applied = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document": plan.to_string()}),
			"apply-team",
		)
		.await
		.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
	let initial = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_read",
			json!({}),
			"initial-read",
		)
		.await
		.unwrap();
	let card = Uuid::parse_str(initial["cards"]["team-task"].as_str().unwrap()).unwrap();
	let members = initial["plan"]["entries"]["team-task"]["members"]
		.as_array()
		.unwrap()
		.iter()
		.map(|m| {
			(
				Uuid::parse_str(m["task_id"].as_str().unwrap()).unwrap(),
				Uuid::parse_str(m["thread_id"].as_str().unwrap()).unwrap(),
			)
		})
		.collect();
	(scenario, root, authority, card, members)
}

#[derive(Clone, Copy)]
enum PlanShape {
	Small,
	SharedUpstream,
	DistinctSources,
}

#[derive(Debug)]
struct PathMetrics {
	sql: usize,
	heads: usize,
	journals: usize,
	drive_fetches: usize,
	message_fetches: usize,
	prep_elapsed: std::time::Duration,
	e2e_elapsed: std::time::Duration,
}

async fn measure_plan_shape(
	fixture: common::ApplicationFixture,
	shape: PlanShape,
) -> (PathMetrics, PathMetrics) {
	use crate::statements::recorded;
	let participants = match shape {
		PlanShape::Small => 1,
		PlanShape::SharedUpstream | PlanShape::DistinctSources => 6,
	};
	let (scenario, root, authority, card, members) =
		setup_plan_scenario(fixture, participants).await;
	let owner: String =
		sqlx::query_scalar("SELECT owner_subject FROM authorization_threads WHERE thread_id = $1")
			.bind(scenario.thread)
			.fetch_one(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	match shape {
		PlanShape::Small => {}
		PlanShape::SharedUpstream => {
			let shared = insert_upstream_source(&scenario, &root, card, &owner, true).await;
			for &(task_id, thread_id) in &members {
				attach_member_upstream(&scenario, &root, task_id, thread_id, &shared).await;
			}
		}
		PlanShape::DistinctSources => {
			for &(task_id, thread_id) in &members {
				let distinct = insert_upstream_source(&scenario, &root, card, &owner, true).await;
				attach_member_upstream(&scenario, &root, task_id, thread_id, &distinct).await;
			}
		}
	}

	let prep_start = std::time::Instant::now();
	let (prep_val, prep_sql) = recorded(authority.plan_view(&scenario.runtime, &root)).await;
	let prep_elapsed = prep_start.elapsed();
	let prep_val = prep_val.unwrap();
	assert_eq!(
		prep_val["plan"]["entries"]["team-task"]["members"]
			.as_array()
			.unwrap()
			.len(),
		participants
	);

	let tool_start = std::time::Instant::now();
	let (tool_val, tool_sql) = recorded(authority.task_plan_call(
		&scenario.runtime,
		&root,
		"task_plan_read",
		json!({}),
		"measure-tool",
	))
	.await;
	let tool_elapsed = tool_start.elapsed();
	let tool_val = tool_val.unwrap();
	assert_eq!(
		tool_val["plan"]["entries"]["team-task"]["members"]
			.as_array()
			.unwrap()
			.len(),
		participants
	);

	let api_start = std::time::Instant::now();
	let (card_val, api_sql) = recorded(scenario.card()).await;
	let api_elapsed = api_start.elapsed();
	assert_eq!(
		card_val["task_plan"]["plan"]["entries"]["team-task"]["members"]
			.as_array()
			.unwrap()
			.len(),
		participants
	);

	let summarize = |stmts: &[String], prep_elapsed, e2e_elapsed| {
		let (heads, journals) = journal_reads(stmts);
		PathMetrics {
			sql: stmts.len(),
			heads,
			journals,
			drive_fetches: stmts.iter().filter(|s| s.contains("drive_entries")).count(),
			message_fetches: stmts
				.iter()
				.filter(|s| s.contains("FROM \"messages\""))
				.count(),
			prep_elapsed,
			e2e_elapsed,
		}
	};
	let prep_journals = prep_sql
		.iter()
		.filter(|s| s.contains("subnode_journal_events"))
		.count();
	eprintln!(
		"prep shape={participants} sql={} journals={prep_journals} elapsed={prep_elapsed:?}",
		prep_sql.len()
	);
	(
		summarize(&tool_sql, prep_elapsed, tool_elapsed),
		summarize(&api_sql, prep_elapsed, api_elapsed),
	)
}

// ADR 0116 § Verifying Task Plan reads: compare small plan, many-Participant
// shared-upstream plan, and distinct-sources plan across both entry points.
#[rstest::rstest]
#[tokio::test]
async fn plan_reads_compare_small_shared_upstream_and_distinct_sources(
	#[future(awt)]
	#[from(common::direct_application)]
	small_fixture: common::ApplicationFixture,
	#[future(awt)]
	#[from(common::direct_application)]
	shared_fixture: common::ApplicationFixture,
	#[future(awt)]
	#[from(common::direct_application)]
	distinct_fixture: common::ApplicationFixture,
) {
	let (small_tool, small_api) = measure_plan_shape(small_fixture, PlanShape::Small).await;
	let (shared_tool, shared_api) =
		measure_plan_shape(shared_fixture, PlanShape::SharedUpstream).await;
	let (distinct_tool, distinct_api) =
		measure_plan_shape(distinct_fixture, PlanShape::DistinctSources).await;
	eprintln!(
		"small:    tool={small_tool:?} api={small_api:?}\n\
		 shared:   tool={shared_tool:?} api={shared_api:?}\n\
		 distinct: tool={distinct_tool:?} api={distinct_api:?}"
	);

	// Measured cold baseline: small=(665 tool, 320 api), shared=(1167 tool, 929 api),
	// distinct=(1762 tool, 1634 api). Keep ~15-20% headroom as regression ceilings.
	for (label, m, max_sql, max_journals) in [
		("small_tool", &small_tool, 800, 2),
		("small_api", &small_api, 400, 3),
		("shared_tool", &shared_tool, 1350, 2),
		("shared_api", &shared_api, 1100, 3),
		("distinct_tool", &distinct_tool, 2000, 2),
		("distinct_api", &distinct_api, 1850, 3),
	] {
		assert!((1..=max_journals).contains(&m.heads), "{label}: {m:?}");
		assert!(m.journals <= max_journals, "{label}: {m:?}");
		assert!(m.sql <= max_sql, "{label}: {m:?}");
		eprintln!("{label}: prep={:?} e2e={:?}", m.prep_elapsed, m.e2e_elapsed);
	}
	assert!(
		shared_tool.drive_fetches <= 2 && shared_api.drive_fetches <= 2,
		"shared drive_entries must not scale with 6 participants: tool={shared_tool:?} api={shared_api:?}"
	);
	assert!(
		shared_tool.message_fetches <= 2 && shared_api.message_fetches <= 2,
		"shared message fetches must not scale with 6 participants: tool={shared_tool:?} api={shared_api:?}"
	);
	assert!(
		shared_tool.sql <= distinct_tool.sql && shared_api.sql <= distinct_api.sql,
		"shared upstream must not issue more SQL than distinct sources: shared=({shared_tool:?},{shared_api:?}) distinct=({distinct_tool:?},{distinct_api:?})"
	);
}

// ADR 0116 § What one read may cache & § Verifying Task Plan reads:
// revoke a shared source before the read and between two Participant checks.
#[rstest::rstest]
#[tokio::test]
async fn plan_reads_reflect_revocation_before_and_between_participant_checks(
	#[future(awt)]
	#[from(common::direct_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::testing::on_next_member_check;

	let (scenario, root, authority, card, members) = setup_plan_scenario(fixture, 2).await;
	let driver = scenario.runtime.store.pool.fixture_driver();
	let owner: String =
		sqlx::query_scalar("SELECT owner_subject FROM authorization_threads WHERE thread_id = $1")
			.bind(scenario.thread)
			.fetch_one(driver)
			.await
			.unwrap();
	let shared = insert_upstream_source(&scenario, &root, card, &owner, true).await;
	let file_id = shared.file_id;
	for &(task_id, thread_id) in &members {
		attach_member_upstream(&scenario, &root, task_id, thread_id, &shared).await;
	}

	// Deny `node.administer` so `private/<other>/...` paths on the shared Drive
	// entry deny reads cleanly without taking any `authorization_threads` row lock.
	let admin_token = common::administrator_token(&scenario.runtime.store.pool).await;
	let (status, mut bundle) =
		common::get(&scenario.app, &admin_token, "/api/authorization/acme").await;
	assert_eq!(status, 200, "{bundle}");
	let mut policy = bundle["bundle"].take();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id": "revocation-requires-readable-drive-path",
		"effect": "deny",
		"subjects": {"any": true},
		"actions": ["node.administer"],
		"resources": {"kinds": ["node"]}
	}));
	common::replace_policy(&scenario.runtime.store, "acme", policy).await;

	// Helper to restore or revoke read access to the shared Drive entry.
	let set_entry_revoked = |revoked: bool| {
		let driver = driver.clone();
		let path = if revoked {
			"private/revoked-owner/shared.txt"
		} else {
			"shared.txt"
		};
		async move {
			sqlx::query("UPDATE drive_entries SET path = $2 WHERE id = $1")
				.bind(file_id)
				.bind(path)
				.execute(&driver)
				.await
				.unwrap();
		}
	};

	for use_tool in [true, false] {
		set_entry_revoked(false).await;
		// First check passes with both members visible.
		let visible = if use_tool {
			authority
				.task_plan_call(
					&scenario.runtime,
					&root,
					"task_plan_read",
					json!({}),
					"before-revoke",
				)
				.await
				.unwrap()["plan"]["entries"]["team-task"]["members"]
				.clone()
		} else {
			scenario.card().await["task_plan"]["plan"]["entries"]["team-task"]["members"].clone()
		};
		assert_eq!(visible.as_array().unwrap().len(), 2, "tool={use_tool}");

		// 1) Revocation BETWEEN Participant 0 and Participant 1 checks.
		let hook_driver = driver.clone();
		on_next_member_check(
			scenario.thread,
			Box::new(move || {
				Box::pin(async move {
					sqlx::query(
						"UPDATE drive_entries SET path = 'private/revoked-owner/shared.txt' WHERE id = $1",
					)
					.bind(file_id)
					.execute(&hook_driver)
					.await
					.unwrap();
				})
			}),
		);
		let mid_read = if use_tool {
			authority
				.task_plan_call(
					&scenario.runtime,
					&root,
					"task_plan_read",
					json!({}),
					"mid-revoke",
				)
				.await
				.unwrap()["plan"]["entries"]["team-task"]["members"]
				.clone()
		} else {
			scenario.card().await["task_plan"]["plan"]["entries"]["team-task"]["members"].clone()
		};
		assert!(
			!mid_read.as_array().unwrap().is_empty(),
			"Participant A already passed before revocation (tool={use_tool}): {mid_read}"
		);

		// Very next read in the same Run / API must immediately hide both members.
		let after_mid = if use_tool {
			authority
				.task_plan_call(
					&scenario.runtime,
					&root,
					"task_plan_read",
					json!({}),
					"next-read-after-revoke",
				)
				.await
				.unwrap()["plan"]["entries"]["team-task"]["members"]
				.clone()
		} else {
			scenario.card().await["task_plan"]["plan"]["entries"]["team-task"]["members"].clone()
		};
		assert_eq!(
			after_mid.as_array().unwrap().len(),
			0,
			"next read must reflect withdrawal immediately (tool={use_tool}): {after_mid}"
		);

		// 2) Revocation BEFORE a fresh read starts must hide both members immediately.
		let pre_revoked = if use_tool {
			authority
				.task_plan_call(
					&scenario.runtime,
					&root,
					"task_plan_read",
					json!({}),
					"revoked-before-read",
				)
				.await
				.unwrap()["plan"]["entries"]["team-task"]["members"]
				.clone()
		} else {
			scenario.card().await["task_plan"]["plan"]["entries"]["team-task"]["members"].clone()
		};
		assert_eq!(
			pre_revoked.as_array().unwrap().len(),
			0,
			"pre-revoked read must return zero visible members (tool={use_tool}): {pre_revoked}"
		);
	}
}

// ADR 0116 § What one read may cache & § Verifying Task Plan reads:
// restricted upstream reads hide new deliveries / results, and reopening a Task
// never mixes status, outcome, outcome_reason, and completion_message_id across attempts.
#[rstest::rstest]
#[tokio::test]
async fn plan_reads_hide_restricted_deliveries_and_never_mix_reopened_attempts(
	#[future(awt)]
	#[from(common::direct_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::testing::on_next_member_check;

	let (scenario, root, authority, card, members) = setup_plan_scenario(fixture, 2).await;
	let driver = scenario.runtime.store.pool.fixture_driver();
	let owner: String =
		sqlx::query_scalar("SELECT owner_subject FROM authorization_threads WHERE thread_id = $1")
			.bind(scenario.thread)
			.fetch_one(driver)
			.await
			.unwrap();

	let (p0_task, p0_thread) = members[0];
	let (p1_task, p1_thread) = members[1];
	let clean = insert_upstream_source(&scenario, &root, card, &owner, true).await;
	let restricted = insert_upstream_source(&scenario, &root, card, "restricted-owner", true).await;

	// Deny access to `restricted` message/drive sources for all subjects.
	let admin_token = common::administrator_token(&scenario.runtime.store.pool).await;
	let (status, mut bundle) =
		common::get(&scenario.app, &admin_token, "/api/authorization/acme").await;
	assert_eq!(status, 200, "{bundle}");
	let mut policy = bundle["bundle"].take();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id": "deny-restricted-source",
		"effect": "deny",
		"subjects": {"any": true},
		"actions": ["*"],
		"resources": {
			"kinds": ["message", "drive_file"],
			"ids": [restricted.message_id, restricted.file_id]
		}
	}));
	common::replace_policy(&scenario.runtime.store, "acme", policy).await;

	// Complete Participant 0 cleanly (attempt 1) and deliver a clean result.
	let msg_a1 = Uuid::new_v4();
	let run_a1 = ensure_member_run(
		&scenario.runtime.store.pool,
		root.node.as_str(),
		&root.home_node,
		p0_task,
		p0_thread,
	)
	.await;
	let insert_completion = |msg_id: Uuid,
	                         task_id: Uuid,
	                         thread_id: Uuid,
	                         run_id: Uuid,
	                         key: &str,
	                         outcome: &str,
	                         reason: &str| {
		let driver = driver.clone();
		let pool = scenario.runtime.store.pool.clone();
		let sender = owner.clone();
		let key = key.to_owned();
		let outcome = outcome.to_owned();
		let reason = reason.to_owned();
		async move {
			sqlx::query(
				"INSERT INTO messages (id,tenant,thread_id,sender,content,idempotency_key,run_id,completion) \
				 VALUES ($1,'acme',$2,$3,'Delivered',$4,$5,$6)",
			)
			.bind(msg_id)
			.bind(thread_id)
			.bind(&sender)
			.bind(&key)
			.bind(run_id)
			.bind(json!({"task_id": task_id, "outcome": outcome}))
			.execute(&driver)
			.await
			.unwrap();
			let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
			aidash_server::database::lock_order::execute_update_for_mode(
				&mut *tx,
				aidash_server::database::lock_order::LockResource::Tasks,
				vec![aidash_server::database::lock_order::LockKey::Uuid(task_id)],
				aidash_server::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value("status", "COMPLETED")
						.value("outcome", outcome.clone())
						.value("outcome_reason", reason.clone())
						.value("completion_key", key.clone())
						.value_expr(
							reinhardt::query::Alias::new("revision"),
							reinhardt::query::Expr::col("revision")
								.add(reinhardt::query::Expr::value(1_i64)),
						)
						.and_where(
							reinhardt::query::Expr::col("id")
								.eq(reinhardt::query::Expr::value(task_id)),
						);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
	};

	insert_completion(
		msg_a1,
		p0_task,
		p0_thread,
		run_a1,
		"attempt-1",
		"done",
		"First attempt succeeded",
	)
	.await;
	sqlx::query(
		"INSERT INTO authorization_run_outputs (run_id,tenant,thread_id,resource_kind,resource_id) \
		 VALUES ($1,'acme',$2,'task',$3), ($1,'acme',$2,'message',$4) ON CONFLICT DO NOTHING",
	)
	.bind(run_a1)
	.bind(p0_thread)
	.bind(p0_task)
	.bind(msg_a1)
	.execute(driver)
	.await
	.unwrap();

	// 1) Attempt 1 -> Reopen -> Attempt 2: both entry points must report
	// consistent status, outcome, outcome_reason, and completion_message_id.
	for use_tool in [true, false] {
		let read = if use_tool {
			authority
				.task_plan_call(
					&scenario.runtime,
					&root,
					"task_plan_read",
					json!({}),
					"read-attempt-1",
				)
				.await
				.unwrap()
		} else {
			scenario.card().await["task_plan"].clone()
		};
		let m0 = read["plan"]["entries"]["team-task"]["members"]
			.as_array()
			.unwrap()
			.iter()
			.find(|m| m["task_id"] == json!(p0_task))
			.unwrap()
			.clone();
		assert_eq!(m0["status"], "COMPLETED", "tool={use_tool}: {m0}");
		assert_eq!(m0["outcome"], "done", "tool={use_tool}: {m0}");
		assert_eq!(
			m0["outcome_reason"], "First attempt succeeded",
			"tool={use_tool}: {m0}"
		);
		assert_eq!(
			m0["completion_message_id"],
			json!(msg_a1),
			"tool={use_tool}: {m0}"
		);
	}

	let mut tx = scenario
		.runtime
		.store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(p0_task)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("status", "RUNNING")
				.value_expr(
					reinhardt::query::Alias::new("outcome"),
					reinhardt::query::Expr::null(),
				)
				.value_expr(
					reinhardt::query::Alias::new("outcome_reason"),
					reinhardt::query::Expr::null(),
				)
				.value_expr(
					reinhardt::query::Alias::new("completion_key"),
					reinhardt::query::Expr::null(),
				)
				.value_expr(
					reinhardt::query::Alias::new("revision"),
					reinhardt::query::Expr::col("revision")
						.add(reinhardt::query::Expr::value(1_i64)),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(p0_task)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	for use_tool in [true, false] {
		let read = if use_tool {
			authority
				.task_plan_call(
					&scenario.runtime,
					&root,
					"task_plan_read",
					json!({}),
					"read-reopened",
				)
				.await
				.unwrap()
		} else {
			scenario.card().await["task_plan"].clone()
		};
		let m0 = read["plan"]["entries"]["team-task"]["members"]
			.as_array()
			.unwrap()
			.iter()
			.find(|m| m["task_id"] == json!(p0_task))
			.unwrap()
			.clone();
		assert_eq!(m0["status"], "RUNNING", "tool={use_tool}: {m0}");
		assert!(m0["outcome"].is_null(), "tool={use_tool}: {m0}");
		assert!(m0["outcome_reason"].is_null(), "tool={use_tool}: {m0}");
		assert!(
			m0["completion_message_id"].is_null(),
			"stale attempt 1 completion_message_id leaked (tool={use_tool}): {m0}"
		);
	}

	let msg_a2 = Uuid::new_v4();
	insert_completion(
		msg_a2,
		p0_task,
		p0_thread,
		run_a1,
		"attempt-2",
		"could_not",
		"Second attempt could not finish",
	)
	.await;
	sqlx::query(
		"INSERT INTO authorization_run_outputs (run_id,tenant,thread_id,resource_kind,resource_id) \
		 VALUES ($1,'acme',$2,'message',$3)",
	)
	.bind(run_a1)
	.bind(p0_thread)
	.bind(msg_a2)
	.execute(driver)
	.await
	.unwrap();
	for use_tool in [true, false] {
		let read = if use_tool {
			authority
				.task_plan_call(
					&scenario.runtime,
					&root,
					"task_plan_read",
					json!({}),
					"read-attempt-2",
				)
				.await
				.unwrap()
		} else {
			scenario.card().await["task_plan"].clone()
		};
		let m0 = read["plan"]["entries"]["team-task"]["members"]
			.as_array()
			.unwrap()
			.iter()
			.find(|m| m["task_id"] == json!(p0_task))
			.unwrap()
			.clone();
		assert_eq!(m0["status"], "COMPLETED", "tool={use_tool}: {m0}");
		assert_eq!(m0["outcome"], "could_not", "tool={use_tool}: {m0}");
		assert_eq!(
			m0["outcome_reason"], "Second attempt could not finish",
			"tool={use_tool}: {m0}"
		);
		assert_eq!(
			m0["completion_message_id"],
			json!(msg_a2),
			"tool={use_tool}: {m0}"
		);
	}

	// 2) Hook: while checking Participant 0, upstream `clean.run_id` reads the restricted
	// drive_file and produces Participant 1's completion message.
	let hook_driver = driver.clone();
	let hook_pool = scenario.runtime.store.pool.clone();
	let clean_run = clean.run_id;
	let restricted_thread = restricted.thread_id;
	let restricted_file = restricted.file_id;
	let p1_msg = Uuid::new_v4();
	let hook_owner = owner.clone();
	let root_node = root.node.clone();
	let root_home = root.home_node.clone();
	on_next_member_check(
		scenario.thread,
		Box::new(move || {
			Box::pin(async move {
				let run_b = ensure_member_run(
					&hook_pool,
					root_node.as_str(),
					&root_home,
					p1_task,
					p1_thread,
				)
				.await;
				deliver_read(
					&hook_driver,
					clean_run,
					restricted_thread,
					"drive_file",
					restricted_file,
				)
				.await;
				sqlx::query(
					"INSERT INTO drive_run_reads (id,tenant,thread_id,run_id,entry_id) VALUES ($1,'acme',$2,$3,$4)",
				)
				.bind(Uuid::new_v4())
				.bind(restricted_thread)
				.bind(clean_run)
				.bind(restricted_file)
				.execute(&hook_driver)
				.await
				.unwrap();
				let clean_thread =
					clean_thread_of(restricted_thread, clean_run, &hook_driver).await;
				deliver_read(&hook_driver, run_b, clean_thread, "run", clean_run).await;
				sqlx::query(
					"INSERT INTO authorization_run_reads (run_id,tenant,thread_id,resource_kind,resource_id) \
					 VALUES ($1,'acme',$2,'run',$3)",
				)
				.bind(run_b)
				.bind(clean_thread)
				.bind(clean_run)
				.execute(&hook_driver)
				.await
				.unwrap();
				sqlx::query(
					"INSERT INTO messages (id,tenant,thread_id,sender,content,idempotency_key,run_id,completion) \
					 VALUES ($1,'acme',$2,$3,'Restricted delivery','b-1',$4,$5)",
				)
				.bind(p1_msg)
				.bind(p1_thread)
				.bind(&hook_owner)
				.bind(run_b)
				.bind(json!({"task_id": p1_task, "outcome": "done"}))
				.execute(&hook_driver)
				.await
				.unwrap();
				sqlx::query(
					"INSERT INTO authorization_run_outputs (run_id,tenant,thread_id,resource_kind,resource_id) \
					 VALUES ($1,'acme',$2,'task',$3), ($1,'acme',$2,'message',$4) ON CONFLICT DO NOTHING",
				)
				.bind(run_b)
				.bind(p1_thread)
				.bind(p1_task)
				.bind(p1_msg)
				.execute(&hook_driver)
				.await
				.unwrap();
			})
		}),
	);

	// Both entry points must hide Participant 1 (whose upstream read the restricted file)
	// and never include any restricted result in `results`.
	for use_tool in [true, false] {
		let read = if use_tool {
			authority
				.task_plan_call(
					&scenario.runtime,
					&root,
					"task_plan_read",
					json!({}),
					"check-restricted",
				)
				.await
				.unwrap()
		} else {
			scenario.card().await["task_plan"].clone()
		};
		let ms = read["plan"]["entries"]["team-task"]["members"]
			.as_array()
			.unwrap();
		assert!(
			ms.iter().all(|m| m["task_id"] != json!(p1_task)),
			"restricted p1 must remain hidden (tool={use_tool}): {ms:?}"
		);
		if use_tool {
			assert_eq!(ms.len(), 1, "p0 stays visible with attempt 2: {ms:?}");
			assert_eq!(ms[0]["task_id"], json!(p0_task));
			assert_eq!(ms[0]["completion_message_id"], json!(msg_a2));
		}
		assert!(
			read["results"]
				.as_array()
				.is_none_or(|results| results.iter().all(|r| r["version"] != json!(p1_msg))),
			"{read}"
		);
	}

	// Attempting to confirm Participant 1's restricted delivery must be refused.
	let refused = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_confirm",
			json!({"task": "team-task", "result": "blocked-output", "message": p1_msg}),
			"confirm-restricted",
		)
		.await;
	assert!(
		refused.is_err(),
		"restricted delivery confirmation must fail: {refused:?}"
	);
}

async fn clean_thread_of(_fallback: Uuid, run_id: Uuid, driver: &sqlx::PgPool) -> Uuid {
	sqlx::query_scalar("SELECT thread_id FROM task_executions WHERE id = $1")
		.bind(run_id)
		.fetch_one(driver)
		.await
		.unwrap()
}

// ADR 0116 § Verifying Task Plan reads: a database timeout must fail loudly and
// remain clearly distinguishable from a successful read of an empty plan.
#[rstest::rstest]
#[tokio::test]
async fn plan_reads_distinguish_timeout_from_empty_plan(
	#[future(awt)]
	#[from(common::direct_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::{
		StepAuthority, testing::force_next_plan_read_timeout,
	};

	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Confirm empty vs timeout."})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Proceed?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();

	// 1) Normal reads on an empty plan succeed on both entry points.
	let (status, ok_api) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology", scenario.thread),
	)
	.await;
	assert_eq!(status, 200, "{ok_api}");
	assert_eq!(ok_api["task_plan"]["plan"]["entries"], json!({}));

	let ok_tool = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_read",
			json!({}),
			"empty-ok",
		)
		.await
		.unwrap();
	assert_eq!(ok_tool["plan"]["entries"], json!({}));

	// 2) Forced DB statement_timeout fails HTTP API and tool rather than returning {}.
	force_next_plan_read_timeout(scenario.thread);
	let (timeout_status, timeout_body) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology", scenario.thread),
	)
	.await;
	assert!(
		timeout_status >= 500,
		"API timeout must fail with 5xx, got {timeout_status}: {timeout_body}"
	);

	force_next_plan_read_timeout(scenario.thread);
	let timeout_tool = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_read",
			json!({}),
			"empty-timeout",
		)
		.await;
	assert!(
		timeout_tool.is_err(),
		"tool timeout must fail loudly instead of returning empty plan: {timeout_tool:?}"
	);

	// 3) Next read without timeout recovers cleanly.
	let (recovery_status, recovered) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology", scenario.thread),
	)
	.await;
	assert_eq!(recovery_status, 200, "{recovered}");
	assert_eq!(recovered["task_plan"]["plan"]["entries"], json!({}));
}
