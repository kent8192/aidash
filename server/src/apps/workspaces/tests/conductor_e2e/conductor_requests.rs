//! #2098 E2E: Conductor Requests, typed continuations and wait permits
//! (ADR 0240). Every scenario drives the real worker, the scripted provider,
//! PostgreSQL and the HTTP APIs through the shared `Scenario`, with the
//! Deployment's Conductor Request switch on.
//!
//! The provider answers by role: the Conductor from its script and then from
//! a scenario's `brain`, each Participant from its own turns, judges with a
//! met verdict. Race scenarios park the Conductor on a person's question and
//! step its tools through `StepAuthority`, the authority its worker holds, so
//! a test decides exactly where a reply, a stop or a commit falls.
use super::topology::member_inputs;
use super::work_queue_items::{
	MET_JSON, PAGES_QUEUE, answer_human, extract_messages, item_id_from_text, item_record,
	ocr_topology, participant_from_text, pending_human_request_matching, queue_summary, tool_names,
};
use super::*;
use aidash_domain::conductor_request::{
	ConductorRequest, ConductorRequestId, ConductorRequestKind, ConductorRequestLedger,
	ConductorWake, DeliveryState, RequestOrigin, RequestResolutionOutcome, RequestStage,
	TerminalClosure,
};
use aidash_domain::conductor_wait::AbandoningWait;
use aidash_domain::media::{MediaSourceRef, PageImageOrigin, PageImageSelection};
use aidash_domain::{RunControl, RunControlAction, RunState, WaitingState};
use aidash_server::authorization::services::execution::{StepAuthority, testing};
use aidash_server::database::test_root;
use std::collections::{BTreeMap, BTreeSet};

// ---------------------------------------------------------------- the router

/// One scripted model turn: it reads the request's text and returns the reply.
type Turn = Box<dyn FnMut(&str) -> Value + Send>;

/// The Conductor's answer once its script runs out.
type Brain = Box<dyn FnMut(&str) -> Value + Send>;

const IDLE: &str = "The team is on it; I report once it returns.";
const HOLD: &str = "Hold on while I review the team's requests.";
const DONE: &str = "Nothing more to do.";

#[derive(Default)]
struct Script {
	conductor: VecDeque<Turn>,
	brain: Option<Brain>,
	members: BTreeMap<String, VecDeque<Turn>>,
	/// Work Queue seats by (Participant, item).
	items: BTreeMap<(String, String), VecDeque<Turn>>,
	known: Vec<String>,
	queue_members: BTreeSet<String>,
	conductor_prompts: Vec<String>,
	/// Every judge prompt body captured by the scripted provider.
	judge_prompts: Vec<String>,
	/// Every request text a Participant (or an item seat, `id/item`) read.
	prompts: BTreeMap<String, Vec<String>>,
	/// The tools of a Participant's last request.
	tools: BTreeMap<String, Vec<String>>,
}

type Shared = Arc<Mutex<Script>>;

impl Script {
	fn team(known: &[&str]) -> Self {
		Self {
			known: known.iter().map(|id| (*id).to_owned()).collect(),
			..Self::default()
		}
	}

	fn member(&mut self, id: &str, turns: impl IntoIterator<Item = Value>) {
		self.members.insert(id.into(), replies(turns));
	}

	fn seat(&mut self, id: &str, item: &str, turns: impl IntoIterator<Item = Value>) {
		self.items.insert((id.into(), item.into()), replies(turns));
	}
}

fn fixed(reply: Value) -> Turn {
	Box::new(move |_: &str| reply.clone())
}

fn replies(values: impl IntoIterator<Item = Value>) -> VecDeque<Turn> {
	values.into_iter().map(fixed).collect()
}

/// Answer provider requests by role (see the module comment).
fn install(scenario: &Scenario, script: Shared) {
	scenario.respond_with(move |body| {
		if run_message_catch_up(body) {
			// Large notices can be references: read each before the summary.
			let context = common::captured_context(body);
			let snapshot = &context["snapshot"];
			let required = snapshot["run_messages"]
				.as_array()
				.into_iter()
				.flatten()
				.filter(|entry| entry["requires_thread_read"] == true)
				.map(|entry| &entry["record"]["id"])
				.chain(
					snapshot["deferred_run_message_reads"]
						.as_array()
						.into_iter()
						.flatten(),
				);
			for id in required {
				if !context["history"].as_array().unwrap().iter().any(|event| {
					event["call"]["name"] == "thread_read"
						&& &event["call"]["arguments"]["id"] == id
				}) {
					return Some(call("thread_read", json!({"kind":"message","id":id})));
				}
			}
			return Some(say(
				"Check each outstanding request before ending the turn.",
			));
		}
		let tools = tool_names(body);
		let (text, _) = extract_messages(body);
		// Notes quoted inside JSON tool results read as the model reads them.
		let text = unquoted(&text);
		if tools.is_empty() {
			if text.contains("\"previous_item_ids\":") {
				return execution_summary_reply(body, "The items are summarised.");
			}
			if text.contains("You judge whether") {
				script.lock().unwrap().judge_prompts.push(text);
				return Some(say(MET_JSON));
			}
			return None;
		}
		let mut script = script.lock().unwrap();
		if tools.iter().any(|name| {
			matches!(
				name.as_str(),
				"goal_propose" | "task_plan_apply" | "request_reply"
			)
		}) {
			script.conductor_prompts.push(text.clone());
			if let Some(mut turn) = script.conductor.pop_front() {
				return Some(turn(text.as_str()));
			}
			return script.brain.as_mut().map(|brain| brain(text.as_str()));
		}
		// An isolated first reading names no Participant, and neither does its
		// Task once the reading is released: only the Task's title,
		// `queue/item/seat`, says whose turn it is.
		let named = (!text.contains("Independent first reading is active"))
			.then(|| participant_from_text(&text, &script.known))
			.flatten();
		let (participant, item) = if named.is_none()
			&& let Some((participant, item)) = script
				.items
				.keys()
				.filter_map(|seat| {
					let (id, item) = seat;
					let at = text.find(&format!("{PAGES_QUEUE}/{item}/{id}"))?;
					Some((at, seat))
				})
				.min_by_key(|(at, _)| *at)
				.map(|(_, seat)| seat.clone())
		{
			(participant, Some(item))
		} else {
			// A Participant no scenario scripts finishes quietly.
			let Some(participant) = named else {
				return Some(say(DONE));
			};
			let item = script
				.queue_members
				.contains(&participant)
				.then(|| item_id_from_text(&text))
				.flatten();
			(participant, item)
		};
		let key = match &item {
			Some(item) => format!("{participant}/{item}"),
			None => participant.clone(),
		};
		script
			.prompts
			.entry(key.clone())
			.or_default()
			.push(text.clone());
		script.tools.insert(key, tools);
		let turn = match item {
			Some(item) => script
				.items
				.get_mut(&(participant, item))
				.and_then(VecDeque::pop_front),
			None => script
				.members
				.get_mut(&participant)
				.and_then(VecDeque::pop_front),
		};
		Some(turn.map_or_else(|| say(DONE), |mut turn| turn(text.as_str())))
	});
}

/// Open a Card with the Conductor Request switch on and `script` answering.
async fn open(fixture: &common::ApplicationFixture, script: Script) -> (Scenario, Shared) {
	let scenario = Scenario::open(fixture, false, Vec::new()).await;
	scenario.runtime.store.set_conductor_requests(true);
	scenario.runtime.store.set_image_hold_recovery(true);
	let shared = Arc::new(Mutex::new(script));
	install(&scenario, shared.clone());
	(scenario, shared)
}

// ------------------------------------------------------------ the Conductor

/// A Conductor Request notice as the Conductor reads it.
#[derive(Clone, Debug)]
struct Notice {
	kind: ConductorRequestKind,
	id: String,
	from: String,
	proposal: Option<String>,
}

/// `text` with JSON string escapes undone, so a note quoted inside a tool
/// result or a snapshot matches as plain text.
pub(super) fn unquoted(text: &str) -> String {
	// A request body may nest the text in several layers of JSON strings.
	let mut text = text.to_owned();
	loop {
		let next = text.replace("\\n", "\n").replace("\\\"", "\"");
		if next == text {
			return text;
		}
		text = next;
	}
}

/// Every Conductor Request notice in `text`, in the order they arrived.
fn notices(text: &str) -> Vec<Notice> {
	let mut ids = BTreeSet::new();
	unquoted(text)
		.split("Aidash notice [conductor_request_opened]")
		.skip(1)
		.filter_map(|block| {
			// The first quote names the request.
			let named = block.lines().find_map(|line| line.strip_prefix("> "))?;
			let named: Value = serde_json::Deserializer::from_str(named)
				.into_iter()
				.next()?
				.ok()?;
			let from = &named["from"];
			let from = match (from["participant"].as_str(), from["queue"].as_str()) {
				(Some(participant), Some(queue)) => format!(
					"{participant} (item {queue}/{}, attempt {})",
					from["item"].as_str()?,
					from["attempt"]
				),
				(Some(participant), None) => participant.to_owned(),
				(None, _) => "a person (Graph View)".to_owned(),
			};
			Some(Notice {
				kind: serde_json::from_value(named["kind"].clone()).ok()?,
				id: named["request_id"].as_str()?.to_owned(),
				from,
				proposal: named["proposal"].as_str().map(str::to_owned),
			})
		})
		.filter(|notice| ids.insert(notice.id.clone()))
		.collect()
}

/// Whether `text` holds an Aidash notice `code` that names `id` and quotes `words`.
pub(super) fn told(text: &str, code: &str, id: impl std::fmt::Display, words: &str) -> bool {
	let id = id.to_string();
	unquoted(text)
		.split("Aidash notice [")
		.any(|notice| notice.starts_with(code) && notice.contains(&id) && notice.contains(words))
}

/// The delivery references named by the result notices in `text`.
pub(super) fn delivery_refs(text: &str) -> Vec<Uuid> {
	text.split("has delivery_ref ")
		.skip(1)
		.filter_map(|tail| tail.get(..36)?.parse().ok())
		.collect()
}

/// The fields quoted by the first Aidash notice `code` in `text`.
pub(super) fn quoted_fields(text: &str, code: &str) -> Option<Value> {
	let text = unquoted(text);
	let (_, notice) = text.split_once(&format!("Aidash notice [{code}]"))?;
	let (_, quote) = notice.split_once("\n> ")?;
	serde_json::Deserializer::from_str(quote)
		.into_iter()
		.next()?
		.ok()
}

/// Everything the Agent reads of a refused call: the refusal's own sentence and
/// the words it quotes (#2199).
fn refusal_words(error: &aidash_server::Error) -> String {
	let aidash_server::Error::ToolRefused(refusal) = error else {
		panic!("not a tool refusal: {error:?}");
	};
	refusal.words()
}

/// How the notice of a seat names its Participant. Match it in `unquoted` text
/// when the text is JSON.
pub(super) fn seat_marker(id: &str) -> String {
	json!({"participant_id": id}).to_string()
}

/// The notices a brain has already acted on.
#[derive(Default)]
struct Seen(BTreeSet<String>);

impl Seen {
	/// The first notice in `text` not acted on yet, now marked.
	fn next(&mut self, text: &str) -> Option<Notice> {
		let notice = notices(text)
			.into_iter()
			.find(|notice| !self.0.contains(&notice.id))?;
		self.0.insert(notice.id.clone());
		Some(notice)
	}
}

fn ask_person(prompt: &str) -> Value {
	call("human_request", json!({"kind":"QUESTION","prompt":prompt}))
}

fn reply(id: &str, message: &str) -> Value {
	call("request_reply", json!({"request_id":id,"message":message}))
}

/// Goal, team and hand-off: the Conductor then waits on its team.
fn opening(document: &Value) -> VecDeque<Turn> {
	replies([
		call("goal_propose", json!({"goal":"Check the report."})),
		call("topology_apply", json!({"document":document.to_string()})),
		call("work_handoff", json!({"instruction":"Check the report."})),
	])
}

/// Goal and a Task Plan whose Tasks start at once.
fn plan_opening(plan: &Value) -> VecDeque<Turn> {
	replies([
		call("goal_propose", json!({"goal":"Check the report."})),
		call("task_plan_apply", json!({"document":plan.to_string()})),
	])
}

/// A Conductor that waits on the person whenever it wakes, so the test
/// steps its tools.
fn holding() -> Brain {
	Box::new(|_: &str| ask_person(HOLD))
}

/// Two Participants: `lead` is the Entry and Exit Point and may ask `helper`.
fn pair(lead: &str, helper: &str) -> Value {
	json!({
		"participants":[
			{"id":lead,"agent":"research@1.0.0","why":"standard"},
			{"id":helper,"agent":"research@1.0.0","why":"standard"}
		],
		"threads":[{
			"id":format!("link-{lead}"),"participants":[lead,helper],"writers":[lead,helper],
			"ask":[[lead,helper]],"pass":[],"why":"standard"
		}],
		"entry_points":[lead],"exit_points":[lead],"why_entry_exit":"standard"
	})
}

fn plan_task(id: &str, document: Value) -> Value {
	json!({"id":id,"deliverable":format!("The {id} result"),
		"completion_criteria":format!("The {id} result is checked."),"topology":document,
		"dependencies":[]})
}

fn plan(revision: u64, tasks: impl IntoIterator<Item = Value>) -> Value {
	let operations: Vec<Value> = tasks
		.into_iter()
		.map(|task| json!({"operation":"append","task":task}))
		.collect();
	json!({"revision":revision,"operations":operations})
}

// ------------------------------------------------------------ observations

async fn worker(s: &Scenario) -> Harness {
	Harness {
		federation: s.runtime.clone(),
	}
}

/// Tick the worker (and the queue evaluator when idle) until `done` holds.
async fn drive<F, Fut>(s: &Scenario, what: &str, mut done: F)
where
	F: FnMut() -> Fut,
	Fut: std::future::Future<Output = bool>,
{
	let worker = worker(s).await;
	for _ in 0..400 {
		if done().await {
			return;
		}
		if !Box::pin(worker.worker_once()).await.unwrap() {
			Box::pin(testing::work_queue_evaluation_pass(&s.runtime, Utc::now()))
				.await
				.unwrap();
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
	}
	let root = conductor(s).await;
	panic!(
		"never reached: {what}; Conductor {:?} {:?}; ledger {:?}",
		root.phase(),
		root.control,
		stored(s).await.map(|stored| stored.ledger)
	);
}

async fn conductor(s: &Scenario) -> Run {
	aidash_server::database::test_root(async |outside| {
		s.runtime.store.run(outside, &TEST_FIXTURE, s.run).await
	})
	.await
	.unwrap()
}

/// The Card's ledger row as PostgreSQL holds it. Every read checks that the
/// row's summary columns agree with the ledger it stores.
async fn stored(s: &Scenario) -> Option<testing::StoredConductorRequests> {
	let stored = testing::conductor_requests(&s.runtime, s.thread)
		.await
		.unwrap()?;
	assert_row_parity(&stored);
	Some(stored)
}

/// PostgreSQL snapshot parity, part 1: `open_requests` and `owes_delivery`,
/// which the sweep reads without decoding the ledger, are what the domain
/// ledger itself says (ADR 0240 §1, §7).
fn assert_row_parity(stored: &testing::StoredConductorRequests) {
	let ledger = &stored.ledger;
	let open = ledger.open_requests().count();
	let owes = ledger.requests().any(|request| {
		if request.is_open() {
			*request.conductor_wake() == ConductorWake::Pending
		} else {
			request.stage().is_outstanding()
		}
	});
	assert_eq!(
		(
			usize::try_from(stored.open_requests).unwrap(),
			stored.owes_delivery
		),
		(open, owes),
		"the row's summary disagrees with its ledger: {ledger:?}"
	);
}

/// PostgreSQL snapshot parity, part 2: the Card Writer's commit-time
/// evaluation, built from the rows in PostgreSQL, refuses the Conductor's
/// completion over exactly the requests the stored domain ledger keeps open.
async fn assert_wait_parity(s: &Scenario) {
	let ledger = ledger(s).await;
	let mut expected = ledger.conductor_may_wait().err().unwrap_or_default();
	let mut evaluated = testing::conductor_wait(&s.runtime, s.run, None, &[])
		.await
		.unwrap()
		.map(|denial| denial.open_requests().to_vec())
		.unwrap_or_default();
	expected.sort();
	evaluated.sort();
	assert_eq!(evaluated, expected, "{ledger:?}");
}

async fn ledger(s: &Scenario) -> ConductorRequestLedger {
	stored(s)
		.await
		.expect("the Card ran the Conductor Request contract")
		.ledger
}

fn entry<'a>(ledger: &'a ConductorRequestLedger, id: &str) -> &'a ConductorRequest {
	ledger
		.requests()
		.find(|request| request.id().to_string() == id)
		.unwrap_or_else(|| panic!("{id} is not in {ledger:?}"))
}

fn open_ids(ledger: &ConductorRequestLedger) -> Vec<String> {
	ledger
		.open_requests()
		.map(|request| request.id().to_string())
		.collect()
}

fn origin_run(request: &ConductorRequest) -> Uuid {
	match request.origin() {
		RequestOrigin::TeamMember { run, .. } | RequestOrigin::WorkQueueParticipant { run, .. } => {
			*run
		}
		RequestOrigin::Person { .. } => panic!("a person's request has no Run"),
	}
}

/// The Runs of Participant `id` across the Card's Subnodes.
async fn member_runs(s: &Scenario, id: &str) -> Vec<Run> {
	let store = &s.runtime.store;
	let marker = seat_marker(id);
	let mut runs = Vec::new();
	for run in
		aidash_server::database::test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
	{
		if run.id == s.run {
			continue;
		}
		let task = aidash_server::database::test_root(async |outside| {
			store.task(outside, &TEST_FIXTURE, run.task_id).await
		})
		.await
		.unwrap();
		if task.title == id || task.description.contains(&marker) {
			runs.push(run);
		}
	}
	runs
}

async fn run(s: &Scenario, id: Uuid) -> Run {
	aidash_server::database::test_root(async |outside| {
		s.runtime.store.run(outside, &TEST_FIXTURE, id).await
	})
	.await
	.unwrap()
}

async fn inputs(s: &Scenario, run: Uuid) -> Vec<aidash_domain::run_input::RunInput> {
	test_root(async |outside| {
		s.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, run)
			.await
	})
	.await
	.unwrap()
}

/// The replies a Run received from its Conductor Requests.
async fn replies_to(s: &Scenario, run: Uuid) -> Vec<String> {
	inputs(s, run)
		.await
		.into_iter()
		.filter(|input| {
			input
				.idempotency_key
				.starts_with(aidash_domain::run_input::CONDUCTOR_REPLY_PREFIX)
		})
		.map(|input| input.content)
		.collect()
}

fn prompts(shared: &Shared, key: &str) -> Vec<String> {
	shared
		.lock()
		.unwrap()
		.prompts
		.get(key)
		.cloned()
		.unwrap_or_default()
}

fn conductor_prompts(shared: &Shared) -> Vec<String> {
	shared.lock().unwrap().conductor_prompts.clone()
}

/// Rows of `sql` (one text column, `$1` bound to `bind`) under deployment scope.
async fn texts(s: &Scenario, sql: &str, bind: Uuid) -> Vec<String> {
	let mut tx = begin_fixture_deployment(s.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let rows = sqlx::query_scalar::<_, String>(sql)
		.bind(bind)
		.fetch_all(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	rows
}

/// The `kind` events recorded on the Card, as JSON.
async fn events(s: &Scenario, kind: &str) -> Vec<Value> {
	texts(
		s,
		&format!("SELECT data::text FROM events WHERE kind = '{kind}' AND thread_id = $1"),
		s.thread,
	)
	.await
	.iter()
	.map(|text| serde_json::from_str(text).unwrap())
	.collect()
}

/// Every message whose recorded producer is `run`.
async fn produced_by(s: &Scenario, run: Uuid) -> Vec<String> {
	texts(
		s,
		"SELECT m.content FROM messages m JOIN authorization_publications p ON p.resource_kind = 'message' AND p.resource_id = m.id WHERE p.producer_run_id = $1",
		run,
	)
	.await
}

/// Every message posted on the Card's own Thread.
async fn card_messages(s: &Scenario) -> Vec<String> {
	texts(
		s,
		"SELECT content FROM messages WHERE thread_id = $1 OR thread_id IN (SELECT id FROM threads WHERE card_thread_id = $1)",
		s.thread,
	)
	.await
}

/// Make `run` defer new inputs, as a worker lease that has not fenced its
/// input ledger does, or take that lease away again.
async fn defer_inputs(s: &Scenario, run: Uuid, deferred: bool) {
	let mut tx = begin_fixture_deployment(s.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	// A lease change on a Run with inputs is a worker's write.
	sqlx::query("SET LOCAL aidash.input_ledger_worker = 'true'")
		.execute(&mut *tx)
		.await
		.unwrap();
	let changed = if deferred {
		sqlx::query(
			"UPDATE task_executions SET lease_owner = $2, ledger_worker_ready = false WHERE id = $1",
		)
		.bind(run)
		.bind(Uuid::new_v4())
		.execute(&mut *tx)
		.await
		.unwrap()
	} else {
		sqlx::query("UPDATE task_executions SET lease_owner = NULL WHERE id = $1")
			.bind(run)
			.execute(&mut *tx)
			.await
			.unwrap()
	};
	assert_eq!(changed.rows_affected(), 1);
	tx.commit().await.unwrap();
}

/// Say whether a worker has fenced the input ledger of the unleased `run`.
async fn fence_inputs(s: &Scenario, run: Uuid, ready: bool) {
	let mut tx = begin_fixture_deployment(s.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let changed = sqlx::query("UPDATE task_executions SET ledger_worker_ready = $2 WHERE id = $1")
		.bind(run)
		.bind(ready)
		.execute(&mut *tx)
		.await
		.unwrap();
	assert_eq!(changed.rows_affected(), 1);
	tx.commit().await.unwrap();
}

/// Whether `run` is parked on its own Conductor Request.
fn parked_on_request(run: &Run) -> bool {
	run.phase() == RunPhase::Waiting && run.recovery.conductor_request.is_some()
}

/// What `tool` returned to `run`, in call order.
fn receipts(run: &Run, tool: &str) -> Vec<Value> {
	run.context
		.events()
		.filter_map(|event| match event {
			aidash_domain::context::ContextEvent::Tool { call, result, .. }
				if call.name == tool =>
			{
				Some(receipt(result))
			}
			_ => None,
		})
		.collect()
}

/// The Conductor's step authority for a call the test makes in its place.
async fn authority(s: &Scenario) -> (StepAuthority, Run) {
	let root = conductor(s).await;
	(
		test_root(async |outside| StepAuthority::begin(outside, &s.runtime, &root).await)
			.await
			.unwrap(),
		root,
	)
}

/// Wait until the Conductor holds on the person again and answer nothing.
async fn until_holding(s: &Scenario) {
	drive(s, "the Conductor holds on the person", || async {
		conductor(s).await.phase() == RunPhase::Waiting
			&& pending_human_request_matching(s, HOLD).await.is_some()
	})
	.await;
}

// ================================================================ scenarios

/// 1. A Conductor Question and a Topology Request each wake the asking
/// Participant as soon as the Conductor replies: the reply is the wake.
#[rstest::rstest]
#[tokio::test]
async fn a_reply_wakes_the_asking_participant_at_once(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["a", "b"]);
	script.conductor = opening(&star_team(&["b"], "standard"));
	let mut seen = Seen::default();
	script.brain = Some(Box::new(move |text: &str| match seen.next(text) {
		Some(n) if n.kind == ConductorRequestKind::ConductorQuestion => {
			reply(&n.id, "Section 2 matters most.")
		}
		Some(n) => reply(&n.id, "One reviewer is enough."),
		None => say(IDLE),
	}));
	script.member(
		"a",
		[
			call(
				"conductor_ask",
				json!({"question":"Which section matters most?"}),
			),
			call(
				"topology_request",
				json!({"reason":"Add a second reviewer for section 2."}),
			),
			call("work_return", json!({"content":"Section 2 checked."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the Conductor completes", || async {
		conductor(&s).await.phase() == RunPhase::Completed
	})
	.await;

	let ledger = ledger(&s).await;
	assert_eq!(ledger.requests().count(), 2, "{ledger:?}");
	// The ledger is keyed by ID, not by arrival: find each by its kind.
	let of = |kind| {
		ledger
			.requests()
			.find(|request| request.kind() == kind)
			.unwrap_or_else(|| panic!("no {kind:?} in {ledger:?}"))
	};
	let question = of(ConductorRequestKind::ConductorQuestion);
	let topology = of(ConductorRequestKind::TopologyRequest);
	assert_eq!(
		question.outcome(),
		Some(&RequestResolutionOutcome::Answered {
			message: "Section 2 matters most.".into()
		})
	);
	assert_eq!(
		topology.outcome(),
		Some(&RequestResolutionOutcome::Declined {
			reason: "One reviewer is enough.".into()
		})
	);
	let asker = origin_run(question);
	for request in [question, topology] {
		assert!(
			matches!(request.delivery(), Some(DeliveryState::Delivered { run, .. }) if *run == asker),
			"{request:?}"
		);
	}
	// Each reply is in the very next request the Participant made.
	let a = prompts(&shared, "a");
	assert!(
		a[0..1]
			.iter()
			.all(|text| !text.contains("The Conductor answered")),
		"{a:?}"
	);
	assert!(told(
		&a[1],
		"conductor_answered",
		question.id(),
		"Section 2 matters most."
	));
	assert!(told(
		&a[2],
		"conductor_declined",
		topology.id(),
		"One reviewer is enough."
	));
	assert!(
		shared.lock().unwrap().tools["a"]
			.iter()
			.any(|tool| tool == "conductor_ask")
	);
	let conductor_text = conductor_prompts(&shared).join("\n");
	let opened = notices(&conductor_text);
	for id in [question.id().to_string(), topology.id().to_string()] {
		assert!(
			opened
				.iter()
				.any(|notice| notice.id == id && notice.from == "a"),
			"{conductor_text}"
		);
	}
	assert_eq!(events(&s, "conductor_request.opened").await.len(), 2);
	assert_eq!(events(&s, "conductor_request.resolved").await.len(), 2);
	let stored = stored(&s).await.unwrap();
	assert_eq!((stored.open_requests, stored.owes_delivery), (0, false));
}

/// 2. A Participant's Task Plan proposal opens a request; rejecting it needs a
/// reason and wakes the proposer with that reason.
#[rstest::rstest]
#[tokio::test]
async fn a_rejected_plan_proposal_wakes_its_proposer_with_the_reason(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let change = plan(1, [plan_task("review", pair("rw", "rh"))]);
	let mut script = Script::team(&["w", "h"]);
	script.conductor = plan_opening(&plan(0, [plan_task("check", pair("w", "h"))]));
	let mut seen = Seen::default();
	let mut reject_loaded = false;
	let mut pending_reject: Option<String> = None;
	let mut retry: Option<String> = None;
	script.brain = Some(Box::new(move |text: &str| {
		if let Some(proposal) = pending_reject.take() {
			retry = Some(proposal.clone());
			return call(
				"task_plan_reject",
				json!({"proposal":proposal,"reason":"  "}),
			);
		}
		if let Some(proposal) = retry.take() {
			return call(
				"task_plan_reject",
				json!({"proposal":proposal,"reason":"The plan already covers the review."}),
			);
		}
		match seen.next(text).and_then(|notice| notice.proposal) {
			Some(proposal) if !reject_loaded => {
				reject_loaded = true;
				pending_reject = Some(proposal);
				call("capability_load", json!({"alias": "task_plan_reject"}))
			}
			Some(proposal) => {
				retry = Some(proposal.clone());
				call(
					"task_plan_reject",
					json!({"proposal":proposal,"reason":"  "}),
				)
			}
			None => say(IDLE),
		}
	}));
	script.member(
		"w",
		[
			call(
				"topology_request",
				json!({"task_plan":change,"reason":"Add an independent review."}),
			),
			call("work_return", json!({"content":"Checked."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the proposer reads the rejection", || async {
		prompts(&shared, "w").len() >= 2
	})
	.await;
	let ledger = ledger(&s).await;
	let request = ledger.requests().next().unwrap();
	assert!(request.proposal().is_some(), "{request:?}");
	assert_eq!(
		request.outcome(),
		Some(&RequestResolutionOutcome::Declined {
			reason: "The plan already covers the review.".into()
		})
	);
	assert!(matches!(
		request.delivery(),
		Some(DeliveryState::Delivered { .. })
	));
	assert!(told(
		&prompts(&shared, "w")[1],
		"conductor_declined",
		request.id(),
		"The plan already covers the review."
	));
	assert!(
		conductor_prompts(&shared).iter().any(|text| text.contains(
			"The call does not say why the proposal is rejected, which its proposer reads."
		)),
		"an empty reason is refused first"
	);
}

/// 3. While a request is open, a wait that changes nothing is refused with the
/// open requests listed, a turn end comes back as Goal feedback, and the
/// second identical refusal pauses the Conductor with an Intervention.
#[rstest::rstest]
#[tokio::test]
async fn an_open_request_refuses_idle_waits_and_the_second_refusal_pauses_the_conductor(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["w", "h"]);
	script.conductor = plan_opening(&plan(0, [plan_task("check", pair("w", "h"))]));
	let mut seen = Seen::default();
	let mut after: VecDeque<Value> = VecDeque::new();
	script.brain = Some(Box::new(move |text: &str| {
		if seen.next(text).is_some() {
			after.extend([say("I will decide later."), say("Still deciding.")]);
			return call(
				"task_plan_apply",
				json!({"document":json!({"revision":1,"operations":[]}).to_string()}),
			);
		}
		after.pop_front().unwrap_or_else(|| say(IDLE))
	}));
	script.member(
		"w",
		[call(
			"conductor_ask",
			json!({"question":"Which totals should I trust?"}),
		)],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the Conductor is paused", || async {
		conductor(&s).await.control == RunControl::Paused
	})
	.await;
	let ledger = ledger(&s).await;
	let open = open_ids(&ledger);
	assert_eq!(open.len(), 1, "{ledger:?}");
	let id = &open[0];
	let prompts = conductor_prompts(&shared);
	// The no-op wait: refused, the open request named, nothing committed.
	assert!(
		prompts.iter().any(|text| {
			text.contains("plan_open_conductor_requests")
				&& text.contains("Open Conductor Requests")
				&& text.contains(id.as_str())
		}),
		"{prompts:?}"
	);
	// The first refused turn end comes back as Goal feedback naming it.
	let feedback = format!("Conductor Requests still need a decision: {id}.");
	assert!(prompts.iter().any(|text| text.contains(&feedback)));
	// The Root's own Intervention, open until a person acts.
	let kinds = texts(
		&s,
		"SELECT kind FROM run_interventions WHERE run_id = $1 AND state = 'open'",
		s.run,
	)
	.await;
	assert_eq!(kinds, ["conductor_requests_unresolved"]);
	// No third model call: the pause stops the model, not another refusal.
	assert_eq!(
		prompts
			.iter()
			.filter(|text| text.contains(&feedback))
			.count(),
		1
	);
}

/// 4. Two requests open; adopting one Proposal commits and the Conductor goes
/// on with the other still open, listed in the result.
#[rstest::rstest]
#[tokio::test]
async fn adopting_one_proposal_continues_with_the_other_request_open(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let change = plan(1, [plan_task("review", pair("rw", "rh"))]);
	let mut script = Script::team(&["cw", "ch", "dw", "dh", "rw", "rh"]);
	script.conductor = plan_opening(&plan(
		0,
		[
			plan_task("check", pair("cw", "ch")),
			plan_task("draft", pair("dw", "dh")),
		],
	));
	let adopted = change.clone();
	let mut adopting = true;
	let mut answered = false;
	script.brain = Some(Box::new(move |text: &str| {
		let all = notices(text);
		let proposal = all.iter().find_map(|notice| notice.proposal.clone());
		let question = all
			.iter()
			.find(|notice| notice.kind == ConductorRequestKind::ConductorQuestion)
			.cloned();
		match (proposal, question) {
			(Some(proposal), Some(_)) if adopting => {
				adopting = false;
				call(
					"task_plan_apply",
					json!({"document":adopted.to_string(),"proposal":proposal}),
				)
			}
			(_, Some(question)) if !adopting && !answered => {
				answered = true;
				reply(&question.id, "Yes, the draft is for the board.")
			}
			_ if adopting => ask_person(HOLD),
			_ => say(IDLE),
		}
	}));
	script.member(
		"cw",
		[
			call(
				"topology_request",
				json!({"task_plan":change,"reason":"Add a review task."}),
			),
			call("work_return", json!({"content":"Checked."})),
		],
	);
	script.member(
		"dw",
		[
			call(
				"conductor_ask",
				json!({"question":"Is the draft for the board?"}),
			),
			call("work_return", json!({"content":"Drafted."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "both requests are open", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 2)
	})
	.await;
	until_holding(&s).await;
	assert_wait_parity(&s).await;
	let hold = pending_human_request_matching(&s, HOLD).await.unwrap();
	answer_human(&s, hold, "Go on.").await;
	drive(&s, "the question is answered", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 0)
	})
	.await;
	let ledger = ledger(&s).await;
	let proposal = ledger
		.requests()
		.find(|request| request.proposal().is_some())
		.unwrap();
	let question = ledger
		.requests()
		.find(|request| request.kind() == ConductorRequestKind::ConductorQuestion)
		.unwrap();
	assert!(
		matches!(
			proposal.outcome(),
			Some(RequestResolutionOutcome::ResolvedByChange { .. })
		),
		"{proposal:?}"
	);
	// The adopting call's result: the change committed, the wait did not,
	// and the request still open is listed.
	let after = conductor_prompts(&shared)
		.into_iter()
		.find(|text| text.contains("\"conductor_wait\""))
		.expect("the adopting result tells the Conductor what is still open");
	assert!(after.contains(&question.id().to_string()), "{after}");
	assert!(after.contains("Conductor Requests still need a decision"));
	assert!(
		member_inputs(&s, "dw")
			.await
			.iter()
			.any(|input| input.contains("Yes, the draft is for the board."))
	);
}

/// 5. A wait a person can end (a call awaiting approval) is allowed while a
/// request is open; the approved change then resolves it.
#[rstest::rstest]
#[tokio::test]
async fn an_approval_wait_holds_the_request_until_the_approved_change_resolves_it(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let runtime = Federation::inject(&fixture.application.context)
		.await
		.unwrap();
	let s = Scenario::open_on(
		runtime,
		fixture.application.clone(),
		false,
		true,
		false,
		vec![],
		Start::Design,
	)
	.await;
	s.runtime.store.set_conductor_requests(true);
	let team = document();
	let bob = common::subject_credential(&s.runtime.store, "acme", "bob").await;
	let (status, posted) = common::post(
		&s.app,
		&bob,
		&format!("/api/threads/{}/topology/requests", s.thread),
		json!({"expected_revision":0,"document":team,"changes":[],
			"reason":"Use this team.","summary":"Use this team."}),
	)
	.await;
	assert_eq!(status, 200, "another writer may send an edit: {posted}");
	let message = posted["message_id"].clone();
	let mut script = Script::team(&["worker"]);
	script.conductor = replies([
		call("thread_read", json!({"kind":"message","id":message})),
		call("goal_propose", json!({"goal":"Check the report."})),
	]);
	let mut seen = Seen::default();
	let document = team.to_string();
	script.brain = Some(Box::new(move |text: &str| match seen.next(text) {
		Some(notice) => call(
			"topology_apply",
			json!({"document":document,"revision":0,"request":message,"resolves":[notice.id]}),
		),
		None => ask_person("The team is in place; continue?"),
	}));
	let shared = Arc::new(Mutex::new(script));
	install(&s, shared.clone());
	let waiting = s
		.advance_until(|run| common::awaited_tool_call(run).is_some())
		.await;
	let (approval, pending) = common::awaited_tool_call(&waiting).unwrap();
	assert_eq!(pending.name, "topology_apply");
	let open = open_ids(&ledger(&s).await);
	assert_eq!(
		open.len(),
		1,
		"the request stays open while the person decides"
	);
	assert!(
		!conductor_prompts(&shared)
			.iter()
			.any(|text| text.contains("still need a decision")),
		"an approval wait is not refused"
	);
	let (status, decided) =
		common::decide_tool_call(&s.app, &s.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decided}");
	drive(&s, "the approved change resolves the request", || async {
		open_ids(&ledger(&s).await).is_empty()
	})
	.await;
	let ledger = ledger(&s).await;
	let request = entry(&ledger, &open[0]);
	assert!(matches!(
		request.outcome(),
		Some(RequestResolutionOutcome::ResolvedByChange { .. })
	));
	assert!(matches!(
		request.delivery(),
		Some(DeliveryState::TerminalClosure(
			TerminalClosure::PersonOrigin { .. }
		))
	));
	assert_eq!(s.card().await["topology"]["revision"], 1);
	assert!(card_messages(&s).await.iter().any(|text| told(
		text,
		"conductor_resolved_by_change",
		&open[0],
		""
	)));
}

/// 6. A reply that cannot reach its Participant now is owed, not lost; an
/// unrelated input does not resume the Participant without it, and the
/// reply arrives once the Participant takes input again.
#[rstest::rstest]
#[tokio::test]
async fn a_pending_delivery_never_resumes_the_participant_on_an_unrelated_input(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["a", "b"]);
	script.conductor = opening(&star_team(&["b"], "standard"));
	script.brain = Some(holding());
	script.member(
		"a",
		[
			call("conductor_ask", json!({"question":"Which page first?"})),
			call("work_return", json!({"content":"Page 2 checked."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the Participant parks on its question", || async {
		let runs = member_runs(&s, "a").await;
		runs.iter().any(parked_on_request)
			&& pending_human_request_matching(&s, HOLD).await.is_some()
	})
	.await;
	until_holding(&s).await;
	let asker = member_runs(&s, "a")
		.await
		.into_iter()
		.find(parked_on_request)
		.unwrap();
	let id = open_ids(&ledger(&s).await).remove(0);
	let request: ConductorRequestId = id.parse().unwrap();
	let calls = prompts(&shared, "a").len();
	// An unrelated note reaches the Participant; then its inbox defers.
	testing::deliver_notice(&s.runtime, asker.id, "An unrelated note.", "unrelated")
		.await
		.unwrap();
	defer_inputs(&s, asker.id, true).await;
	let (authority, root) = authority(&s).await;
	let replied = authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":id,"message":"Start with page 2."}),
			"reply-while-deferred",
		)
		.await
		.unwrap();
	assert_eq!(replied["delivery"], "pending_delivery", "{replied}");
	let owed = stored(&s).await.unwrap();
	assert!(owed.owes_delivery);
	assert_eq!(
		entry(&owed.ledger, &id).stage(),
		RequestStage::PendingDelivery
	);
	assert_wait_parity(&s).await;
	// The gate a woken Participant consults keeps it parked: no resume.
	let gate = test_root(async |outside| {
		s.runtime
			.store
			.conductor_reply(outside, &TEST_FIXTURE, &asker, request)
			.await
	})
	.await
	.unwrap();
	assert!(
		matches!(
			gate,
			aidash_application::ports::execution::ConductorReplyGate::Wait {
				pending_delivery: true
			}
		),
		"an unrelated input does not resume a pending delivery"
	);
	assert!(replies_to(&s, asker.id).await.is_empty());
	assert_eq!(prompts(&shared, "a").len(), calls);
	// Input admission returns, and a wait is checked before the next sweep. The
	// check itself delivers the owed reply and then relies on the Run it went
	// to, in one transaction that takes that Run's row once (ADR 0256). Both
	// waits roll back.
	defer_inputs(&s, asker.id, false).await;
	for ready in [true, false] {
		fence_inputs(&s, asker.id, ready).await;
		assert_eq!(
			testing::conductor_wait(
				&s.runtime,
				s.run,
				Some(AbandoningWait::TeamWait),
				&[asker.task_id],
			)
			.await
			.unwrap(),
			None,
			"the asker is about to read its reply (ready: {ready})"
		);
		let note = testing::participant_wait(&s.runtime, asker.id, request)
			.await
			.unwrap()
			.expect_err("the check has just delivered the reply");
		assert!(note.contains("Start with page 2."), "{note}");
		assert!(replies_to(&s, asker.id).await.is_empty());
	}
	// The Card sweep delivers it for good, and it arrives before the next turn.
	testing::reconcile_pass(&s.runtime).await.unwrap();
	drive(&s, "the Participant resumes with its reply", || async {
		prompts(&shared, "a").len() > calls
	})
	.await;
	let resumed = &prompts(&shared, "a")[calls];
	assert!(resumed.contains("Start with page 2."), "{resumed}");
	assert!(resumed.contains("An unrelated note."), "{resumed}");
	let ledger = ledger(&s).await;
	assert!(matches!(
		entry(&ledger, &id).delivery(),
		Some(DeliveryState::Delivered { run, .. }) if *run == asker.id
	));
	assert!(!stored(&s).await.unwrap().owes_delivery);
}

/// 7. The reverse race: a Participant's wait that would commit after the
/// reply reached it never waits on a delivered request.
#[rstest::rstest]
#[tokio::test]
async fn a_participant_wait_after_the_reply_does_not_wait(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["a", "b"]);
	script.conductor = opening(&star_team(&["b"], "standard"));
	script.brain = Some(holding());
	script.member(
		"a",
		[
			call("conductor_ask", json!({"question":"Which page first?"})),
			call("work_return", json!({"content":"Page 2 checked."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the Participant parks on its question", || async {
		member_runs(&s, "a").await.iter().any(parked_on_request)
	})
	.await;
	until_holding(&s).await;
	let asker = member_runs(&s, "a")
		.await
		.into_iter()
		.find(parked_on_request)
		.unwrap();
	let id = open_ids(&ledger(&s).await).remove(0);
	let request: ConductorRequestId = id.parse().unwrap();
	assert_wait_parity(&s).await;
	// Before the decision the wait commits.
	assert_eq!(
		testing::participant_wait(&s.runtime, asker.id, request)
			.await
			.unwrap(),
		Ok(false)
	);
	let (authority, root) = authority(&s).await;
	let replied = authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":id,"message":"Start with page 2."}),
			"reply-first",
		)
		.await
		.unwrap();
	assert_eq!(replied["delivery"], "delivered", "{replied}");
	// A wait committing now sees the reply and goes on instead.
	let late = testing::participant_wait(&s.runtime, asker.id, request)
		.await
		.unwrap();
	let note = late.expect_err("a delivered request is never waited on");
	assert!(
		told(&note, "conductor_answered", &id, "Start with page 2."),
		"{note}"
	);
	drive(&s, "the Participant resumes", || async {
		prompts(&shared, "a").len() >= 2
	})
	.await;
	assert!(prompts(&shared, "a")[1].contains("Start with page 2."));
}

/// 8. A request that opens while the Conductor cannot take input leaves a
/// durable wake; the sweep delivers it and the Conductor wakes on it.
#[rstest::rstest]
#[tokio::test]
async fn a_request_after_the_conductor_waited_leaves_a_durable_wake(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["a", "b"]);
	script.conductor = opening(&star_team(&["b"], "standard"));
	let mut seen = Seen::default();
	script.brain = Some(Box::new(move |text: &str| match seen.next(text) {
		Some(notice) => reply(&notice.id, "Page 2 first."),
		None => say(IDLE),
	}));
	script.member(
		"a",
		[
			call("conductor_ask", json!({"question":"Which page first?"})),
			call("work_return", json!({"content":"Page 2 checked."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	// The Conductor's team wait commits first, with nothing open.
	s.advance_until(|run| run.recovery.team_wait && run.phase() == RunPhase::Waiting)
		.await;
	defer_inputs(&s, s.run, true).await;
	drive(&s, "the question opens behind the wait", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 1)
	})
	.await;
	let owed = stored(&s).await.unwrap();
	assert!(owed.owes_delivery, "the wake is owed, not dropped");
	let id = open_ids(&owed.ledger).remove(0);
	assert_eq!(
		entry(&owed.ledger, &id).conductor_wake(),
		&ConductorWake::Pending
	);
	let id_text = id.to_string();
	assert!(!inputs(&s, s.run).await.iter().any(|input| {
		notices(&input.content)
			.iter()
			.any(|notice| notice.id == id_text)
	}));
	defer_inputs(&s, s.run, false).await;
	testing::reconcile_pass(&s.runtime).await.unwrap();
	let woken = stored(&s).await.unwrap();
	assert!(
		matches!(
			entry(&woken.ledger, &id).conductor_wake(),
			ConductorWake::Delivered { run, .. } if *run == s.run
		),
		"{:?}",
		woken.ledger
	);
	assert!(inputs(&s, s.run).await.iter().any(|input| {
		notices(&input.content)
			.iter()
			.any(|notice| notice.id == id_text)
	}));
	drive(&s, "the Conductor wakes and answers", || async {
		open_ids(&ledger(&s).await).is_empty()
	})
	.await;
	drive(&s, "the Participant reads the answer", || async {
		prompts(&shared, "a").len() >= 2
	})
	.await;
	assert!(prompts(&shared, "a")[1].contains("Page 2 first."));
}

/// 9. A reply whose response was lost is retried under the same key: the
/// receipt replays, nothing is delivered twice, and another key is refused.
#[rstest::rstest]
#[tokio::test]
async fn a_retried_reply_replays_its_receipt_without_a_second_delivery(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["a", "b"]);
	script.conductor = opening(&star_team(&["b"], "standard"));
	script.brain = Some(holding());
	script.member(
		"a",
		[call(
			"conductor_ask",
			json!({"question":"Which page first?"}),
		)],
	);
	let (s, _shared) = open(&fixture, script).await;
	drive(&s, "the question is open", || async {
		member_runs(&s, "a").await.iter().any(parked_on_request)
	})
	.await;
	until_holding(&s).await;
	let id = open_ids(&ledger(&s).await).remove(0);
	let asker = member_runs(&s, "a")
		.await
		.into_iter()
		.find(parked_on_request)
		.unwrap();
	let (authority, root) = authority(&s).await;
	let input = json!({"request_id":id,"message":"Start with page 2."});
	let first = authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			input.clone(),
			"lost-response",
		)
		.await
		.unwrap();
	let revision = stored(&s).await.unwrap().revision;
	let again = authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			input.clone(),
			"lost-response",
		)
		.await
		.unwrap();
	assert_eq!(first, again, "the retry replays the committed receipt");
	assert_eq!(stored(&s).await.unwrap().revision, revision);
	assert_eq!(replies_to(&s, asker.id).await.len(), 1);
	assert_eq!(events(&s, "conductor_request.resolved").await.len(), 1);
	let refused = authority
		.team_call(&s.runtime, &root, "request_reply", input, "a-new-call")
		.await
		.expect_err("a resolved request takes no second reply");
	let refused = refusal_words(&refused);
	assert!(refused.contains("already resolved"), "{refused}");
	assert_eq!(replies_to(&s, asker.id).await.len(), 1);
	assert_wait_parity(&s).await;
}

/// 10. Root completion and intake take the Card's head in one order: a request
/// that opens while the completion turn is in flight refuses the completion,
/// and once the Card completed no request opens.
#[rstest::rstest]
#[tokio::test]
async fn completion_and_intake_race_on_the_cards_head(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["worker"]);
	script.conductor = replies([call("goal_propose", json!({"goal":"Check the report."}))]);
	let mut seen = Seen::default();
	script.brain = Some(Box::new(move |text: &str| match seen.next(text) {
		Some(notice) => reply(&notice.id, "One worker already covers the request."),
		None => say("The report is checked."),
	}));
	let (s, shared) = open(&fixture, script).await;
	// The edit lands after the completion turn started (the Conductor's
	// second model call answers with its final text), before it commits.
	let (app, token, thread) = (s.app.clone(), s.token.clone(), s.thread);
	let calls = shared.clone();
	let mut posted = false;
	s.before_reply(move |_| {
		let completion = calls.lock().unwrap().conductor_prompts.len() == 2;
		if !completion || std::mem::replace(&mut posted, true) {
			return None;
		}
		let (app, token) = (app.clone(), token.clone());
		Some(Box::pin(async move {
			let (status, body) = common::post(
				&app,
				&token,
				&format!("/api/threads/{thread}/topology/requests"),
				json!({"expected_revision":0,"document":star_team(&["b"], "standard"),
					"changes":[],"reason":"Add a reviewer.","summary":"Add a reviewer."}),
			)
			.await;
			assert_eq!(status, 200, "{body}");
		}))
	});
	drive(&s, "the Conductor completes", || async {
		conductor(&s).await.phase() == RunPhase::Completed
	})
	.await;
	let ledger = ledger(&s).await;
	let request = ledger.requests().next().unwrap();
	let id = request.id().to_string();
	assert!(
		conductor_prompts(&shared)
			.iter()
			.any(|text| text.contains(&format!("Conductor Requests still need a decision: {id}."))),
		"the completion in flight was refused"
	);
	assert!(matches!(
		request.outcome(),
		Some(RequestResolutionOutcome::Declined { .. })
	));
	// After the completion no request opens on the Card.
	let (status, refused) = common::post(
		&s.app,
		&s.token,
		&format!("/api/threads/{}/topology/requests", s.thread),
		json!({"expected_revision":0,"document":document(),"changes":[],
			"reason":"Too late.","summary":"Too late."}),
	)
	.await;
	assert_ne!(status, 200, "{refused}");
	assert_eq!(ledger_len(&s).await, 1);
}

async fn ledger_len(s: &Scenario) -> usize {
	ledger(s).await.requests().count()
}

/// 11. A reply decided while its Participant could not take it is owed; when
/// that Participant is stopped before the delayed delivery, the reply never
/// lands on the stopped Run and the request closes formally instead of
/// staying owed, and a fresh team does not inherit it.
#[rstest::rstest]
#[tokio::test]
async fn a_reply_owed_to_a_stopped_participant_closes_without_reaching_it(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = star_team(&["b"], "standard");
	let mut script = Script::team(&["a", "b"]);
	script.conductor = plan_opening(&plan(0, [plan_task("first", team.clone())]));
	script.brain = Some(holding());
	script.member(
		"a",
		[
			call("conductor_ask", json!({"question":"Which page first?"})),
			call("work_return", json!({"content":"Page 2 checked."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the question is open", || async {
		member_runs(&s, "a").await.iter().any(parked_on_request)
	})
	.await;
	until_holding(&s).await;
	let id = open_ids(&ledger(&s).await).remove(0);
	let stopped = member_runs(&s, "a")
		.await
		.into_iter()
		.find(parked_on_request)
		.unwrap();
	// The reply is decided while the Participant's inbox defers it.
	defer_inputs(&s, stopped.id, true).await;
	let (authority, root) = authority(&s).await;
	let replied = authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":id,"message":"Start with page 2."}),
			"reply-before-stop",
		)
		.await
		.unwrap();
	assert_eq!(replied["delivery"], "pending_delivery", "{replied}");
	assert!(stored(&s).await.unwrap().owes_delivery);
	// The Participant is stopped before the delivery happens.
	defer_inputs(&s, stopped.id, false).await;
	let (status, body) = common::post(
		&s.app,
		&s.token,
		&format!("/api/executions/{}/control", stopped.id),
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	drive(&s, "the stopped Run ends", || async {
		run(&s, stopped.id).await.phase().is_terminal()
	})
	.await;
	testing::reconcile_pass(&s.runtime).await.unwrap();
	let ledger = ledger(&s).await;
	let request = entry(&ledger, &id);
	assert_eq!(
		request.outcome(),
		Some(&RequestResolutionOutcome::Answered {
			message: "Start with page 2.".into()
		}),
		"the decision itself stands"
	);
	assert_eq!(
		request.delivery(),
		Some(&DeliveryState::TerminalClosure(
			TerminalClosure::OriginEnded
		)),
		"{ledger:?}"
	);
	assert!(replies_to(&s, stopped.id).await.is_empty());
	assert_eq!(
		prompts(&shared, "a").len(),
		1,
		"the stopped Run never resumed"
	);
	let after = stored(&s).await.unwrap();
	assert_eq!((after.open_requests, after.owes_delivery), (0, false));
	// A fresh team on the same seat starts clean: nothing is redelivered.
	until_holding(&s).await;
	let (restart, root) = self::authority(&s).await;
	let next = plan(1, [plan_task("second", team.clone())]);
	restart
		.task_plan_call(
			&s.runtime,
			&root,
			"task_plan_apply",
			json!({"document":next.to_string()}),
			"restart-team",
		)
		.await
		.unwrap();
	drive(&s, "the replacement starts", || async {
		prompts(&shared, "a").len() >= 2
	})
	.await;
	testing::reconcile_pass(&s.runtime).await.unwrap();
	let replacement = member_runs(&s, "a")
		.await
		.into_iter()
		.find(|run| run.id != stopped.id)
		.expect("the fresh team started a new Run for a");
	assert!(replies_to(&s, replacement.id).await.is_empty());
	assert!(!prompts(&shared, "a")[1].contains("Start with page 2."));
	assert_eq!(ledger_len(&s).await, 1);
}

/// 11. A reply already delivered but not read when its Run ends is owed to
/// the Run that replaces it on the same seat: the item attempt goes on, the
/// successor reads the reply once, and no second request opens.
#[rstest::rstest]
#[tokio::test]
async fn an_unread_reply_follows_the_seat_to_the_run_that_replaces_its_reader(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&ocr_topology());
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"page-1","instruction":"Read page 1."}
				]}),
			),
			say("The page is queued."),
		],
	);
	// The provider refuses the request that carries the reply. The Run ends
	// there: the reply reached it, but no accepted request ever held it.
	script.seat(
		"reader",
		"page-1",
		[
			call(
				"conductor_ask",
				json!({"question":"Are the totals in euros?"}),
			),
			http_failure(400, None),
			call("pass", json!({"content":"Page 1 read in euros."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the item's question is open", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 1)
	})
	.await;
	until_holding(&s).await;
	let opened = ledger(&s).await;
	let id = open_ids(&opened).remove(0);
	let first = origin_run(entry(&opened, &id));
	let (authority, root) = authority(&s).await;
	let replied = authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":id,"message":"Yes, euros."}),
			"answer-before-replacement",
		)
		.await
		.unwrap();
	assert_eq!(replied["delivery"], "delivered", "{replied}");
	let delivered = ledger(&s).await;
	assert!(
		matches!(
			entry(&delivered, &id).delivery(),
			Some(DeliveryState::Delivered { run, observed: false, .. }) if *run == first
		),
		"{delivered:?}"
	);
	drive(&s, "the replacement Run reads the reply", || async {
		prompts(&shared, "reader/page-1").len() >= 3
	})
	.await;
	assert!(run(&s, first).await.phase().is_terminal());
	let ledger = ledger(&s).await;
	let request = entry(&ledger, &id);
	assert_eq!(
		request.outcome(),
		Some(&RequestResolutionOutcome::Answered {
			message: "Yes, euros.".into()
		}),
		"the decision itself stands"
	);
	let Some(DeliveryState::Delivered { run: successor, .. }) = request.delivery() else {
		panic!("{ledger:?}");
	};
	assert_ne!(*successor, first, "the reply moved to the new Run");
	let received = replies_to(&s, *successor).await;
	assert_eq!(received.len(), 1, "{received:?}");
	assert!(received[0].contains("Yes, euros."), "{received:?}");
	assert!(prompts(&shared, "reader/page-1")[2].contains("Yes, euros."));
	assert_eq!(ledger_len(&s).await, 1, "the successor asked nothing again");
	let card = s.card().await;
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "page-1")["attempts"],
		1,
		"the seat was replaced inside the same item attempt"
	);
}

/// 11. An operation that can bind a successor takes the Card's head before it
/// reads the ledger, also while nobody is owed anything: a request opened and
/// answered while the operation waits is then in the ledger it reads.
#[rstest::rstest]
#[tokio::test]
async fn binding_a_successor_takes_the_card_before_it_reads_the_ledger(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["w", "h"]);
	script.conductor = plan_opening(&plan(0, [plan_task("check", pair("w", "h"))]));
	script.brain = Some(holding());
	let (s, _shared) = open(&fixture, script).await;
	drive(&s, "the planned team starts", || async {
		!member_runs(&s, "w").await.is_empty()
	})
	.await;
	assert_eq!(
		ledger_len_or_zero(&s).await,
		0,
		"no request was ever opened"
	);
	let member = member_runs(&s, "w").await.remove(0);
	assert!(
		testing::binding_waits_for_the_card(&s.runtime, member.id)
			.await
			.unwrap()
	);
}

/// 11, 19. A Run that ended after its reply was delivered and before it read it
/// backs no Conductor wait, also before the next sweep and when it ends
/// between the ledger's update and the decision: the seat gets the reply only
/// with a new Run, and only the Conductor starts that one.
#[rstest::rstest]
#[tokio::test]
async fn a_run_that_ended_unread_backs_no_wait_before_the_sweep(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["a", "b"]);
	// A planned team keeps its Journal on its own Subnode, so the end of its
	// Run is recorded there without the Card's head.
	script.conductor = plan_opening(&plan(
		0,
		[plan_task("check", star_team(&["b"], "standard"))],
	));
	script.brain = Some(holding());
	script.member(
		"a",
		[
			call("conductor_ask", json!({"question":"Which page first?"})),
			call("work_return", json!({"content":"Page 2 checked."})),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	drive(&s, "the question is open", || async {
		member_runs(&s, "a").await.iter().any(parked_on_request)
	})
	.await;
	until_holding(&s).await;
	let id = open_ids(&ledger(&s).await).remove(0);
	let asker = member_runs(&s, "a")
		.await
		.into_iter()
		.find(parked_on_request)
		.unwrap();
	let (authority, root) = authority(&s).await;
	let replied = authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":id,"message":"Start with page 2."}),
			"reply-before-the-end",
		)
		.await
		.unwrap();
	assert_eq!(replied["delivery"], "delivered", "{replied}");
	let wait = async || {
		testing::conductor_wait(
			&s.runtime,
			s.run,
			Some(AbandoningWait::TeamWait),
			&[asker.task_id],
		)
		.await
		.unwrap()
	};
	assert_eq!(wait().await, None, "the asker is about to read its reply");

	// While a permitted wait is not committed yet, the asker cannot end.
	let permitted = testing::conductor_wait_around(
		&s.runtime,
		s.run,
		Some(AbandoningWait::TeamWait),
		&[asker.task_id],
		async {
			assert!(
				testing::run_is_writable(&s.runtime, asker.id)
					.await
					.unwrap()
			);
		},
		async {
			assert!(
				!testing::run_is_writable(&s.runtime, asker.id)
					.await
					.unwrap(),
				"the decision holds the Run it relies on"
			);
		},
	)
	.await
	.unwrap();
	assert_eq!(permitted, None);

	// It ends after the ledger was brought up to date and before the decision.
	let denial = testing::conductor_wait_around(
		&s.runtime,
		s.run,
		Some(AbandoningWait::TeamWait),
		&[asker.task_id],
		async {
			testing::end_run_before_the_sweep(&s.runtime, asker.id)
				.await
				.unwrap();
		},
		async {},
	)
	.await
	.unwrap()
	.expect("the reader ended before the decision");
	assert!(
		!denial.missing_progress().is_empty(),
		"{}",
		denial.message()
	);
	assert!(
		matches!(
			entry(&ledger(&s).await, &id).delivery(),
			Some(DeliveryState::Delivered { run, observed: false, .. }) if *run == asker.id
		),
		"no sweep looked at the Card yet"
	);
	let denial = wait().await.expect("nobody is left to read the reply");
	assert!(
		!denial.missing_progress().is_empty(),
		"{}",
		denial.message()
	);
	assert!(denial.open_requests().is_empty());

	// The no-op plan call sees the same missing reader. There is no decision
	// left to make on the delivered request.
	let error = authority
		.task_plan_call(
			&s.runtime,
			&root,
			"task_plan_apply",
			json!({"document":plan(1, []).to_string()}),
			"wait-after-delivery",
		)
		.await
		.expect_err("the Conductor must restart the reader before it can wait");
	let aidash_server::Error::ToolRefused(refusal) = error else {
		panic!("expected a refused wait, got {error:?}");
	};
	let result = refusal.nothing_ran();
	let reason = result.explanation().unwrap();
	assert_eq!(reason.code().as_str(), "plan_wait_missing_progress_owner");
	assert!(
		reason.quotes()[0]
			.text()
			.contains("Awaited work cannot move")
	);
	assert!(!refusal.words().contains("Open Conductor Requests"));
}

/// 12. A request a Proposal opened is settled only through its Proposal:
/// a generic reply and `resolves` refuse it.
#[rstest::rstest]
#[tokio::test]
async fn a_proposal_request_refuses_a_generic_reply_and_resolves(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let change = plan(1, [plan_task("review", pair("rw", "rh"))]);
	let mut script = Script::team(&["w", "h"]);
	script.conductor = plan_opening(&plan(0, [plan_task("check", pair("w", "h"))]));
	script.brain = Some(holding());
	script.member(
		"w",
		[call(
			"topology_request",
			json!({"task_plan":change,"reason":"Add an independent review."}),
		)],
	);
	let (s, _shared) = open(&fixture, script).await;
	drive(&s, "the proposal is open", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 1)
	})
	.await;
	until_holding(&s).await;
	let id = open_ids(&ledger(&s).await).remove(0);
	let (authority, root) = authority(&s).await;
	let refused = authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":id,"message":"No."}),
			"generic-reply",
		)
		.await
		.expect_err("a Proposal's request takes no generic reply");
	let refused = refusal_words(&refused);
	assert!(refused.contains("belongs to a Proposal"), "{refused}");
	let other = plan(1, [plan_task("audit", pair("aw", "ah"))]);
	let refused = authority
		.task_plan_call(
			&s.runtime,
			&root,
			"task_plan_apply",
			json!({"document":other.to_string(),"resolves":[id]}),
			"resolves-proposal",
		)
		.await
		.expect_err("resolves never names a Proposal's request");
	let refused = refusal_words(&refused);
	assert!(refused.contains("belongs to a Proposal"), "{refused}");
	let ledger = ledger(&s).await;
	assert_eq!(open_ids(&ledger), vec![id]);
	assert_eq!(
		s.card().await["task_plan"]["plan"]["revision"],
		1,
		"the refused change left the plan alone"
	);
	assert_wait_parity(&s).await;
}

/// 13. A Participant Proposal that conflicts with one under review is refused
/// at once: no request opens and the Participant does not wait.
#[rstest::rstest]
#[tokio::test]
async fn a_conflicting_participant_proposal_is_refused_at_once(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let first = plan(1, [plan_task("review", pair("rw", "rh"))]);
	let second = plan(1, [plan_task("audit", pair("aw", "ah"))]);
	let mut script = Script::team(&["cw", "ch", "dw", "dh"]);
	script.conductor = plan_opening(&plan(
		0,
		[
			plan_task("check", pair("cw", "ch")),
			plan_task("draft", pair("dw", "dh")),
		],
	));
	script.brain = Some(holding());
	script.member(
		"cw",
		[call(
			"topology_request",
			json!({"task_plan":first,"reason":"Add a review task."}),
		)],
	);
	script.member(
		"dw",
		[
			call(
				"conductor_ask",
				json!({"question":"May I propose an audit?"}),
			),
			call(
				"topology_request",
				json!({"task_plan":second,"reason":"Add an audit task."}),
			),
			call("work_return", json!({"content":"Drafted."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the proposal and the question are open", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 2)
	})
	.await;
	until_holding(&s).await;
	let ledger_now = ledger(&s).await;
	let question = ledger_now
		.open_requests()
		.find(|request| request.kind() == ConductorRequestKind::ConductorQuestion)
		.unwrap()
		.id()
		.to_string();
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":question,"message":"Yes, propose it."}),
			"allow-audit",
		)
		.await
		.unwrap();
	drive(&s, "the second proposer reads its refusal", || async {
		prompts(&shared, "dw").len() >= 3
	})
	.await;
	let dw = prompts(&shared, "dw");
	assert!(dw[2].contains("proposal_under_review"), "{}", dw[2]);
	let ledger = ledger(&s).await;
	assert_eq!(ledger.requests().count(), 2, "{ledger:?}");
	assert_eq!(
		ledger
			.open_requests()
			.filter(|request| request.proposal().is_some())
			.count(),
		1
	);
}

/// 14. A conflicting Graph View edit stays an unadmitted Draft that opens no
/// request; a reviewed Proposal that `recover_review` returns to Draft keeps
/// its request open.
#[rstest::rstest]
#[tokio::test]
async fn an_unadmitted_draft_opens_nothing_and_a_recovered_draft_stays_open(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let proposed = plan(1, [plan_task("review", pair("rw", "rh"))]);
	let mut script = Script::team(&["w", "h"]);
	script.conductor = plan_opening(&plan(0, [plan_task("check", pair("w", "h"))]));
	script.brain = Some(holding());
	script.member(
		"w",
		[call(
			"topology_request",
			json!({"task_plan":proposed,"reason":"Add an independent review."}),
		)],
	);
	let (s, _shared) = open(&fixture, script).await;
	drive(&s, "the proposal is under review", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 1)
	})
	.await;
	until_holding(&s).await;
	let id = open_ids(&ledger(&s).await).remove(0);
	let messages = card_messages(&s).await.len();
	let edit = plan(1, [plan_task("audit", pair("aw", "ah"))]);
	let (status, posted) = common::post(
		&s.app,
		&s.token,
		&format!("/api/threads/{}/topology/requests", s.thread),
		json!({"expected_revision":1,"task_plan":true,"document":edit,"changes":[],
			"reason":"Audit it too.","summary":"Audit."}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	assert_ne!(posted["plan_review"]["status"], "reviewing", "{posted}");
	assert_eq!(
		ledger_len(&s).await,
		1,
		"an unadmitted Draft opens no request"
	);
	assert_eq!(card_messages(&s).await.len(), messages);
	// The plan moves on: the reviewed Proposal goes back to Draft, and its
	// request stays open for the Conductor to decide.
	let (authority, root) = authority(&s).await;
	authority
		.task_plan_call(
			&s.runtime,
			&root,
			"task_plan_apply",
			json!({"document":plan(1, [plan_task("summary", pair("sw", "sh"))]).to_string()}),
			"move-on",
		)
		.await
		.unwrap();
	let ledger = ledger(&s).await;
	assert_eq!(open_ids(&ledger), vec![id.clone()]);
	let proposals = s.card().await["task_plan"]["proposals"].clone();
	let request_proposal = entry(&ledger, &id).proposal().unwrap().to_string();
	let recovered = proposals
		.as_array()
		.into_iter()
		.flatten()
		.find(|proposal| proposal["id"] == request_proposal)
		.unwrap_or_else(|| panic!("{proposals}"));
	assert_eq!(recovered["status"], "draft", "{proposals}");
}

/// 15. Identical questions: the third is admitted and sets a Send Hold, the
/// fourth is refused `send_held`, and lifting the hold lets the next one
/// through without reopening anything.
#[rstest::rstest]
#[tokio::test]
async fn a_send_hold_stops_the_fourth_identical_question_until_lifted(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let ask = || call("conductor_ask", json!({"question":"Same question."}));
	let mut script = Script::team(&["a", "b"]);
	script.conductor = opening(&star_team(&["b"], "standard"));
	let mut seen = Seen::default();
	script.brain = Some(Box::new(move |text: &str| match seen.next(text) {
		Some(notice) => reply(&notice.id, "Same answer."),
		None => say(IDLE),
	}));
	script.member(
		"a",
		[
			ask(),
			ask(),
			ask(),
			ask(),
			call("conductor_ask", json!({"question":"A new question."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	// The fifth question comes after the person lifted the hold.
	let (app, token, thread) = (s.app.clone(), s.token.clone(), s.thread);
	let mut lifted = false;
	s.before_reply(move |body| {
		let text = extract_messages(body).0;
		let held = text.contains("send_held") && unquoted(&text).contains(&seat_marker("a"));
		if !held || std::mem::replace(&mut lifted, true) {
			return None;
		}
		let (app, token) = (app.clone(), token.clone());
		Some(Box::pin(async move {
			let (status, card) =
				common::get(&app, &token, &format!("/api/threads/{thread}/topology")).await;
			assert_eq!(status, 200, "{card}");
			let hold = card["send_holds"][0]["id"].as_str().unwrap().to_owned();
			let (status, body) = common::post(
				&app,
				&token,
				&format!("/api/threads/{thread}/topology/send-holds/{hold}/lift"),
				json!({}),
			)
			.await;
			assert_eq!(status, 200, "{body}");
			assert_eq!(body["lifted"], true);
		}))
	});
	drive(&s, "the question after the lift opens", || async {
		ledger_len_or_zero(&s).await == 4
	})
	.await;
	let ledger = ledger(&s).await;
	// The third identical question is admitted, the fourth is not, the one
	// after the lift is.
	let same: Vec<&ConductorRequest> = ledger
		.requests()
		.filter(|request| request.text() == "Same question.")
		.collect();
	assert_eq!(same.len(), 3, "{ledger:?}");
	assert_eq!(
		ledger
			.requests()
			.filter(|request| request.text() == "A new question.")
			.count(),
		1,
		"{ledger:?}"
	);
	let a = prompts(&shared, "a");
	assert!(a[4].contains("send_held"), "{}", a[4]);
	// Lifting reopens nothing: the three answered requests stay closed.
	assert!(same.iter().all(|request| !request.is_open()), "{ledger:?}");
	assert!(lifted_once(&s).await);
}

async fn ledger_len_or_zero(s: &Scenario) -> usize {
	stored(s)
		.await
		.map_or(0, |stored| stored.ledger.requests().count())
}

async fn lifted_once(s: &Scenario) -> bool {
	s.card().await["send_holds"]
		.as_array()
		.is_none_or(Vec::is_empty)
}

/// 16. Participants with the same name in two Subnodes: a reply resolves the
/// request of exactly one of them.
#[rstest::rstest]
#[tokio::test]
async fn a_reply_resolves_only_its_own_subnodes_participant(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["a", "b"]);
	script.conductor = plan_opening(&plan(
		0,
		[
			plan_task("check", pair("a", "b")),
			plan_task("draft", pair("a", "b")),
		],
	));
	script.brain = Some(holding());
	let question = || call("conductor_ask", json!({"question":"Which page first?"}));
	script.member(
		"a",
		[
			question(),
			question(),
			call("work_return", json!({"content":"Done."})),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	drive(&s, "both namesakes ask", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 2)
	})
	.await;
	until_holding(&s).await;
	let ledger_now = ledger(&s).await;
	let both: Vec<(String, Uuid, Option<Uuid>)> = ledger_now
		.requests()
		.map(|request| {
			(
				request.id().to_string(),
				origin_run(request),
				request.origin().subnode(),
			)
		})
		.collect();
	assert_ne!(both[0].2, both[1].2, "two Subnodes: {both:?}");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":both[0].0,"message":"Page 2."}),
			"reply-one",
		)
		.await
		.unwrap();
	let ledger = ledger(&s).await;
	assert!(matches!(
		entry(&ledger, &both[0].0).delivery(),
		Some(DeliveryState::Delivered { run, .. }) if *run == both[0].1
	));
	assert_eq!(open_ids(&ledger), vec![both[1].0.clone()]);
	assert_eq!(replies_to(&s, both[0].1).await.len(), 1);
	assert!(replies_to(&s, both[1].1).await.is_empty());
	assert_wait_parity(&s).await;
}

/// 17. A Work Queue item's Topology Request settles with a disposition:
/// `continue_item` keeps the item's pinned Topology and wakes its seat;
/// `migrate_item` moves the item to a successor attempt on the new revision,
/// keeps the Ask another seat still has open and never wakes the old Run.
#[rstest::rstest]
#[tokio::test]
async fn work_queue_item_requests_continue_or_migrate_the_item(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&ocr_topology());
	let mut seen = Seen::default();
	let mut revision = 1;
	let mut document = ocr_topology();
	// The two requests reach the Conductor in either order; remember which
	// revision the migrating change made.
	let migrated_to = Arc::new(Mutex::new(None::<u64>));
	let migrating = migrated_to.clone();
	script.brain = Some(Box::new(move |text: &str| {
		let Some(notice) = seen.next(text) else {
			return say(IDLE);
		};
		let disposition = if notice.from.contains("page-1") {
			"continue_item"
		} else {
			*migrating.lock().unwrap() = Some(revision + 1);
			"migrate_item"
		};
		document["why_entry_exit"] = json!(format!("Revised for {}.", notice.id));
		let mut dispositions = serde_json::Map::new();
		dispositions.insert(notice.id.clone(), json!(disposition));
		let applied = call(
			"topology_apply",
			json!({"document":document.to_string(),"revision":revision,
				"resolves":[notice.id],"dispositions":dispositions}),
		);
		revision += 1;
		applied
	}));
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"page-1","instruction":"Read page 1."},
					{"item_id":"page-2","instruction":"Read page 2."}
				]}),
			),
			say("The pages are queued."),
		],
	);
	script.seat(
		"reader",
		"page-1",
		[
			call(
				"topology_request",
				json!({"reason":"Page 1 needs a wider review."}),
			),
			call("pass", json!({"content":"Page 1 read."})),
		],
	);
	script.seat(
		"reader",
		"page-2",
		[
			call(
				"ask",
				json!({"thread":"review","to":"reviewer","content":"Verify the page 2 totals."}),
			),
			call("pass", json!({"content":"Page 2 read on the new layout."})),
		],
	);
	// The asked seat asks the Conductor, so the item moves with the reader's
	// Ask still unanswered.
	script.seat(
		"reviewer",
		"page-2",
		[
			call(
				"topology_request",
				json!({"reason":"Page 2 needs the new layout."}),
			),
			call("work_return", json!({"content":"The page 2 totals match."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "both item requests are settled", || async {
		stored(&s).await.is_some_and(|stored| {
			stored.ledger.requests().count() == 2 && stored.open_requests == 0
		})
	})
	.await;
	let ledger = ledger(&s).await;
	let by_item = |item: &str| {
		ledger
			.requests()
			.find(|request| {
				matches!(request.origin(), RequestOrigin::WorkQueueParticipant { item_id, .. } if item_id == item)
			})
			.unwrap()
	};
	let (kept, moved) = (by_item("page-1"), by_item("page-2"));
	assert!(matches!(
		kept.outcome(),
		Some(RequestResolutionOutcome::ResolvedByChange { .. })
	));
	assert!(
		matches!(kept.delivery(), Some(DeliveryState::Delivered { run, .. }) if *run == origin_run(kept))
	);
	let Some(RequestResolutionOutcome::MigratedToSuccessor { successor, .. }) = moved.outcome()
	else {
		panic!("{moved:?}");
	};
	assert_eq!(successor.attempt, 2);
	assert!(matches!(
		moved.delivery(),
		Some(DeliveryState::TerminalClosure(
			TerminalClosure::Transferred { .. }
		))
	));
	// The old attempt's Run never hears a reply and does not run on.
	let old = origin_run(moved);
	assert!(replies_to(&s, old).await.is_empty());
	drive(&s, "the old attempt's Run ends", || async {
		run(&s, old).await.phase().is_terminal()
	})
	.await;
	let card = s.card().await;
	let page1 = item_record(&card, PAGES_QUEUE, "page-1");
	assert_eq!(page1["attempts"], 1, "{page1}");
	assert_eq!(
		page1["revision"], 1,
		"continue_item keeps the pinned Topology: {page1}"
	);
	let page2 = item_record(&card, PAGES_QUEUE, "page-2");
	assert_eq!(page2["attempts"], 2, "{page2}");
	let migrated = migrated_to.lock().unwrap().expect("page-2 migrated");
	assert_eq!(
		page2["revision"], migrated,
		"the successor runs on the new revision: {page2}"
	);
	// The successor seat starts once, told what moved and with the question
	// its predecessor left open answered by the Migration.
	drive(&s, "the successor attempt starts", || async {
		prompts(&shared, "reviewer/page-2")
			.iter()
			.skip(1)
			.any(|text| text.contains("this is attempt 2"))
	})
	.await;
	let successor = prompts(&shared, "reviewer/page-2")
		.into_iter()
		.skip(1)
		.find(|text| text.contains("this is attempt 2"))
		.unwrap();
	assert!(
		told(
			&successor,
			"conductor_request_answered_by_migration",
			moved.id(),
			""
		),
		"{successor}"
	);
	// What the old Run had asked arrives as that Run's own text (ADR 0221),
	// so the successor's access is rechecked along it.
	let asked = moved.id().to_string();
	assert!(produced_by(&s, old).await.iter().any(|text| {
		text.starts_with("Aidash notice [asked_conductor_earlier]") && text.contains(&asked)
	}));
	// The Ask the reader had open before the move reaches its successor.
	drive(&s, "the carried Ask is answered", || async {
		prompts(&shared, "reader/page-2")
			.iter()
			.any(|text| text.contains("The page 2 totals match."))
	})
	.await;
	let card = s.card().await;
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "page-2")["attempts"],
		2,
		"no third attempt"
	);
}

/// 17. An item whose Run lost the answer of an external change stays where it
/// is until a person confirmed what became of each such call. The question is
/// tied to its call, so an answer about one call, or one that leaves a call
/// unknown, never lets the item go.
#[rstest::rstest]
#[tokio::test]
async fn an_item_moves_only_once_every_lost_call_is_confirmed(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&ocr_topology());
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"page-1","instruction":"Read page 1."}
				]}),
			),
			say("The page is queued."),
		],
	);
	script.seat(
		"reader",
		"page-1",
		[
			call(
				"topology_request",
				json!({"reason":"Page 1 needs the new layout."}),
			),
			call("pass", json!({"content":"Page 1 read."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the item's request is open", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 1)
	})
	.await;
	until_holding(&s).await;
	let opened = ledger(&s).await;
	let id = open_ids(&opened).remove(0);
	let old = origin_run(entry(&opened, &id));
	drive(&s, "the reader parks on its request", || async {
		parked_on_request(&run(&s, old).await)
	})
	.await;
	let (first, second) = (format!("{old}:lost:1"), format!("{old}:lost:2"));
	for lost in [&first, &second] {
		let mut tx = begin_fixture_deployment(s.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		let inserted = sqlx::query(
			"INSERT INTO invocations SELECT (jsonb_populate_record(call, jsonb_build_object(
				'idempotency_key', $2::text, 'tool', 'publish_page', 'status', 'UNCERTAIN',
				'result', NULL, 'replay_safe', false))).*
			 FROM invocations call WHERE run_id = $1 LIMIT 1",
		)
		.bind(old)
		.bind(lost)
		.execute(&mut *tx)
		.await
		.unwrap();
		assert_eq!(inserted.rows_affected(), 1);
		tx.commit().await.unwrap();
	}

	let (authority, root) = authority(&s).await;
	let mut document = ocr_topology();
	document["why_entry_exit"] = json!("The new layout.");
	let change = json!({"document":document.to_string(),"revision":1,"resolves":[id],
		"dispositions":{id.as_str():"migrate_item"}});
	let migrate = async |key: &str| {
		authority
			.team_call(&s.runtime, &root, "topology_apply", change.clone(), key)
			.await
	};
	let ask = async |lost: &str, key: &str| {
		// The prompt names both calls. Only the argument says which is meant.
		let prompt = format!("Were {first} and {second} published?");
		authority
			.ask_lost_call(&s.runtime, &root, lost, &prompt, key)
			.await
	};
	let answer = async |request: Uuid, response: Value| {
		s.runtime
			.store
			.answer(&TEST_FIXTURE, request, response)
			.await
			.unwrap();
	};

	let refused = refusal_words(&migrate("move-1").await.unwrap_err());
	assert!(
		refused.contains(&first) && refused.contains(&second),
		"{refused}"
	);
	let asked = ask(&first, "ask-1").await.unwrap();
	assert_eq!(ask(&first, "ask-1").await.unwrap().id, asked.id);
	assert!(ask(&first, "ask-again").await.is_err(), "already asked");
	assert!(
		ask("another:call", "ask-unknown").await.is_err(),
		"a person settles only a lost call of this Card"
	);
	answer(asked.id, json!({"outcome":"happened"})).await;
	assert!(ask(&first, "ask-more").await.is_err(), "already confirmed");
	let unclear = ask(&second, "ask-2").await.unwrap();
	answer(unclear.id, json!({"outcome":"unknown"})).await;
	let refused = refusal_words(&migrate("move-2").await.unwrap_err());
	assert!(
		!refused.contains(&first) && refused.contains(&second),
		"{refused}"
	);

	let asked = ask(&second, "ask-3").await.unwrap();
	answer(asked.id, json!({"outcome":"did_not_happen"})).await;
	migrate("move-3").await.unwrap();
	drive(&s, "the successor reads what was confirmed", || async {
		prompts(&shared, "reader/page-1").iter().any(|text| {
			text.contains("confirmed that the change happened")
				&& text.contains("confirmed that the change did not happen")
		})
	})
	.await;
	let card = s.card().await;
	assert_eq!(item_record(&card, PAGES_QUEUE, "page-1")["attempts"], 2);
}

/// 18. A Work Queue item waiting on its Conductor Question is not failed by
/// the queue: evaluation and reconciliation leave it running until the reply.
#[rstest::rstest]
#[tokio::test]
async fn a_waiting_item_request_never_fails_the_item(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&ocr_topology());
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"page-1","instruction":"Read page 1."}
				]}),
			),
			say("The page is queued."),
		],
	);
	script.seat(
		"reader",
		"page-1",
		[
			call(
				"conductor_ask",
				json!({"question":"Are the totals in euros?"}),
			),
			call("pass", json!({"content":"Page 1 read in euros."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the item's question is open", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 1)
	})
	.await;
	until_holding(&s).await;
	let id = open_ids(&ledger(&s).await).remove(0);
	for _ in 0..5 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
		testing::work_queue_settle_ready_items(&s.runtime, &TEST_FIXTURE, s.thread, false)
			.await
			.unwrap();
		testing::reconcile_pass(&s.runtime).await.unwrap();
		tick(&worker(&s).await).await;
	}
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "page-1");
	assert_eq!(item["status"], "running", "{item}");
	assert_eq!(item["attempts"], 1, "{item}");
	assert!(item["error"].is_null(), "{item}");
	assert_eq!(open_ids(&ledger(&s).await), vec![id.clone()]);
	assert_wait_parity(&s).await;
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":id,"message":"Yes, euros."}),
			"answer-item",
		)
		.await
		.unwrap();
	drive(&s, "the item seat resumes with the answer", || async {
		prompts(&shared, "reader/page-1").len() >= 2
	})
	.await;
	assert!(prompts(&shared, "reader/page-1")[1].contains("Yes, euros."));
	let card = s.card().await;
	assert_eq!(item_record(&card, PAGES_QUEUE, "page-1")["attempts"], 1);
}

/// 19. A Conductor wait is allowed with no Runnable node when something a
/// person or a resolver ends backs it, and refused when nothing but the
/// Conductor could move what it awaits.
#[rstest::rstest]
#[tokio::test]
async fn a_wait_needs_a_live_proof_even_with_nothing_runnable(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["a", "b"]);
	script.conductor = opening(&star_team(&["b"], "standard"));
	script.brain = Some(Box::new(|_: &str| say(IDLE)));
	script.member(
		"a",
		[
			ask_person("Which page should I check first?"),
			call("work_return", json!({"content":"Page 2 checked."})),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the Participant waits on the person", || async {
		pending_human_request_matching(&s, "Which page should I check first?")
			.await
			.is_some()
			&& conductor(&s).await.phase() == RunPhase::Waiting
	})
	.await;
	let root = conductor(&s).await;
	let tasks: Vec<Uuid> = root.recovery.team_tasks.clone();
	let asker = member_runs(&s, "a")
		.await
		.into_iter()
		.find(|run| run.phase() == RunPhase::Waiting)
		.unwrap();
	assert!(
		matches!(&asker.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Human { .. })),
		"{:?}",
		asker.state
	);
	assert!(!tasks.is_empty(), "the Conductor awaits its team");
	// Nothing on the Card is Runnable; the person's answer backs the wait.
	assert_eq!(
		testing::conductor_wait(&s.runtime, s.run, Some(AbandoningWait::TeamWait), &tasks)
			.await
			.unwrap(),
		None
	);
	// A person's stop backs it as well: only that person ends it, so the
	// Conductor may sleep meanwhile.
	for (action, control) in [
		(RunControlAction::Pause, RunControl::Paused),
		(RunControlAction::Resume, RunControl::Active),
	] {
		s.runtime
			.store
			.control(&TEST_FIXTURE, asker.id, action)
			.await
			.unwrap();
		let stopped = aidash_server::database::test_root(async |outside| {
			s.runtime.store.run(outside, &TEST_FIXTURE, asker.id).await
		})
		.await
		.unwrap();
		assert_eq!(stopped.control, control);
		assert_eq!(
			testing::conductor_wait(&s.runtime, s.run, Some(AbandoningWait::TeamWait), &tasks)
				.await
				.unwrap(),
			None,
			"{control:?}"
		);
	}
	// A wait that names nothing a person or a resolver moves has no proof:
	// only the Conductor (or the wait ceiling) could end it. The next scenario
	// does the same with seats only the Conductor can put to work.
	let denial = testing::conductor_wait(&s.runtime, s.run, Some(AbandoningWait::TeamWait), &[])
		.await
		.unwrap()
		.expect("a wait backed by nothing is refused");
	assert!(denial.awaits_nothing(), "{}", denial.message());
	assert!(
		denial
			.message()
			.contains("Nothing awaited makes progress on its own"),
		"{}",
		denial.message()
	);
	// The worker commits the backed wait: a person's message wakes the
	// Conductor, it ends its turn, and the wait is not refused.
	let turns = conductor_prompts(&shared).len();
	s.followup("Any news?").await;
	drive(&s, "the Conductor waits again", || async {
		conductor_prompts(&shared).len() > turns && conductor(&s).await.phase() == RunPhase::Waiting
	})
	.await;
	assert!(
		!conductor_prompts(&shared)
			.iter()
			.any(|text| text.contains("The Conductor may not")),
		"a wait backed by a person's answer is never refused"
	);
	let question = pending_human_request_matching(&s, "Which page should I check first?")
		.await
		.unwrap();
	answer_human(&s, question, "Page 2.").await;
	drive(&s, "the Conductor completes", || async {
		conductor(&s).await.phase() == RunPhase::Completed
	})
	.await;
}

/// 19. A team the Conductor designed but never put to work backs no wait:
/// only the Conductor can hand it work. The same wait is allowed once a Duty
/// watch backs it, and the worker then commits it.
#[rstest::rstest]
#[tokio::test]
async fn an_unassigned_team_backs_no_wait_but_a_duty_watch_does(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	enable_duty_webhooks(&fixture.application).await;
	let mut script = Script::team(&["a", "b"]);
	script.conductor = replies([
		call("goal_propose", json!({"goal":"Check the report."})),
		call(
			"topology_apply",
			json!({"document":star_team(&["b"], "standard").to_string()}),
		),
	]);
	// The Conductor holds on the person until the test names a Duty to watch.
	let watch: Arc<Mutex<Option<Value>>> = Arc::default();
	let next = watch.clone();
	let mut observe_loaded = false;
	let mut pending_observe: Option<Value> = None;
	script.brain = Some(Box::new(move |_: &str| {
		if let Some(arguments) = pending_observe.take() {
			return call("task_plan_observe", arguments);
		}
		match next.lock().unwrap().take() {
			Some(arguments) if !observe_loaded => {
				observe_loaded = true;
				pending_observe = Some(arguments);
				call("capability_load", json!({"alias": "task_plan_observe"}))
			}
			Some(arguments) => call("task_plan_observe", arguments),
			None => ask_person(HOLD),
		}
	}));
	let (s, shared) = open(&fixture, script).await;
	until_holding(&s).await;
	let mut tasks = Vec::new();
	for seat in ["a", "b"] {
		tasks.extend(member_runs(&s, seat).await.iter().map(|run| run.task_id));
	}
	let denial = testing::conductor_wait(&s.runtime, s.run, Some(AbandoningWait::TeamWait), &tasks)
		.await
		.unwrap()
		.expect("a team without work backs no wait");
	assert!(denial.awaits_nothing(), "{}", denial.message());
	assert!(prompts(&shared, "a").is_empty(), "no seat was put to work");

	let (status, duty) = common::post(
		&s.app,
		&s.token,
		&format!("/api/threads/{}/duties", s.thread),
		json!({"title":"Build watch","mission":"Watch the build.","procedure":"Read the build.",
			"goal":"Watch the build.","agent":{"id":"research","version":"1.0.0"},
			"trigger":{"kind":"interval","every_seconds":3600}}),
	)
	.await;
	assert_eq!(status, 200, "{duty}");
	let duty = duty["id"].as_str().unwrap();
	let (status, trigger) = common::post(
		&s.app,
		&s.token,
		&format!("/api/duties/{duty}/triggers"),
		json!({"kind":"webhook"}),
	)
	.await;
	assert_eq!(status, 200, "{trigger}");
	*watch.lock().unwrap() = Some(json!({
		"duty":duty,"trigger":trigger["id"],"condition":"Wait for the build."
	}));
	let hold = pending_human_request_matching(&s, HOLD).await.unwrap();
	answer_human(&s, hold, "Watch the build.").await;
	drive(&s, "the Conductor waits on the Duty", || async {
		let root = conductor(&s).await;
		root.phase() == RunPhase::Waiting && root.recovery.team_wait
	})
	.await;
	assert_eq!(
		testing::conductor_wait(&s.runtime, s.run, Some(AbandoningWait::TeamWait), &tasks)
			.await
			.unwrap(),
		None,
		"the Duty watch backs the same wait"
	);
	assert!(
		!conductor_prompts(&shared)
			.iter()
			.any(|text| text.contains("The Conductor may not")),
		"the worker committed the wait without a refusal"
	);
}

/// 20. A Root Task without a Task Plan cannot complete over an open Graph View
/// request; declining it lets the completion through and tells the person.
#[rstest::rstest]
#[tokio::test]
async fn an_open_graph_view_request_blocks_a_planless_completion(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["worker"]);
	let mut steps: VecDeque<Turn> = replies([
		call("goal_propose", json!({"goal":"Check the report."})),
		say("The report is checked."),
	]);
	steps.push_back(Box::new(|text: &str| {
		let notice = notices(text).into_iter().next().expect("the edit's notice");
		reply(&notice.id, "One worker already covers the request.")
	}));
	steps.push_back(fixed(say("The report is checked.")));
	script.conductor = steps;
	let (s, shared) = open(&fixture, script).await;
	let (status, posted) = common::post(
		&s.app,
		&s.token,
		&format!("/api/threads/{}/topology/requests", s.thread),
		json!({"expected_revision":0,"document":star_team(&["b"], "standard"),"changes":[],
			"reason":"Add a reviewer.","summary":"Add a reviewer."}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	drive(&s, "the Conductor completes", || async {
		conductor(&s).await.phase() == RunPhase::Completed
	})
	.await;
	let ledger = ledger(&s).await;
	let request = ledger.requests().next().unwrap();
	let id = request.id().to_string();
	let prompts = conductor_prompts(&shared);
	assert!(
		prompts[2].contains(&format!("Conductor Requests still need a decision: {id}.")),
		"{}",
		prompts[2]
	);
	assert_eq!(
		request.outcome(),
		Some(&RequestResolutionOutcome::Declined {
			reason: "One worker already covers the request.".into()
		})
	);
	assert!(matches!(
		request.delivery(),
		Some(DeliveryState::TerminalClosure(
			TerminalClosure::PersonOrigin { .. }
		))
	));
	assert!(card_messages(&s).await.iter().any(|text| told(
		text,
		"conductor_declined",
		&id,
		"One worker already covers the request."
	)));
	assert!(s.card().await["topology"].is_null());
}

/// The writer switch affects only future admissions, even with request_reply
/// pinned throughout. The first Participant's message cannot settle the second.
#[rstest::rstest]
#[tokio::test]
async fn mixed_topology_requests_only_wake_the_ledger_recipient(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut script = Script::team(&["a", "b", "c", "d"]);
	script.conductor = plan_opening(&plan(0, [plan_task("check", pair("a", "b"))]));
	script.brain = Some(holding());
	for (seat, reason) in [("a", "Review the index."), ("c", "Review the appendix.")] {
		script.member(seat, [call("topology_request", json!({"reason":reason}))]);
	}
	let (s, shared) = open(&fixture, script).await;
	s.runtime.store.set_conductor_requests(false);
	drive(&s, "the Conductor reads the legacy notice", || async {
		requests_mentioning_reason(&s, "Review the index.").await
	})
	.await;
	until_holding(&s).await;
	let text = conductor_prompts(&shared).join("\n");
	let legacy = quoted_fields(&text, "topology_requested").unwrap();
	let message = legacy["message"].as_str().unwrap().parse::<Uuid>().unwrap();
	assert!(notices(&text).is_empty());
	assert!(s.requests.lock().unwrap().iter().any(|request| {
		tool_names(request)
			.iter()
			.any(|tool| tool == "request_reply")
			&& unquoted(&request["messages"].to_string())
				.contains("Do not use request_reply or resolves")
	}));
	assert!(stored(&s).await.is_none());

	s.runtime.store.set_conductor_requests(true);
	let (authority, root) = authority(&s).await;
	let next = plan(1, [plan_task("draft", pair("c", "d"))]);
	authority
		.task_plan_call(
			&s.runtime,
			&root,
			"task_plan_apply",
			json!({"document":next.to_string()}),
			"append-after-activation",
		)
		.await
		.unwrap();
	drive(&s, "the fresh request is waiting", || async {
		member_runs(&s, "c").await.iter().any(parked_on_request)
	})
	.await;
	let history = ledger(&s).await;
	assert_eq!(history.requests().count(), 1);
	let fresh = history.open_requests().next().unwrap();
	let recipient = origin_run(fresh);
	assert_eq!(recipient, member_runs(&s, "c").await[0].id);
	let foreign = ConductorRequestId::mint(Uuid::new_v4(), "another-card");
	for (key, id) in [
		("legacy-message", message.to_string()),
		("foreign-request", foreign.to_string()),
	] {
		let refused = authority
			.team_call(
				&s.runtime,
				&root,
				"request_reply",
				json!({"request_id":id,"message":"No."}),
				key,
			)
			.await
			.expect_err("only a request on this Card can be answered");
		assert!(
			refusal_words(&refused).contains("not on this Card"),
			"{refused:?}"
		);
	}
	authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":fresh.id().to_string(),"message":"The appendix is final."}),
			"decline-new",
		)
		.await
		.unwrap();
	assert!(
		replies_to(&s, member_runs(&s, "a").await[0].id)
			.await
			.is_empty()
	);
	let delivered = replies_to(&s, recipient).await;
	assert_eq!(delivered.len(), 1);
	assert!(told(
		&delivered[0],
		"conductor_declined",
		fresh.id(),
		"The appendix is final."
	));
	assert!(matches!(
		entry(&ledger(&s).await, &fresh.id().to_string()).delivery(),
		Some(DeliveryState::Delivered { run, .. }) if *run == recipient
	));
}

/// 21. An item seat under a legacy Conductor keeps the plain Topology Request
/// it always had. The Conductor reads it as the seat's own text.
#[rstest::rstest]
#[tokio::test]
async fn a_legacy_item_request_reaches_the_conductor_from_its_own_run(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_domain::tool::conductor::DECISIONS_VERSION;
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&ocr_topology());
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"page-1","instruction":"Read page 1."}
				]}),
			),
			say("The page is queued."),
		],
	);
	script.seat(
		"reader",
		"page-1",
		[
			call(
				"topology_request",
				json!({"reason":"Page 1 needs a wider review."}),
			),
			call("pass", json!({"content":"Page 1 read."})),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	s.pin_conductor(DECISIONS_VERSION).await;
	drive(
		&s,
		"the legacy item request reaches the Conductor",
		|| async { requests_mentioning_reason(&s, "Page 1 needs a wider review.").await },
	)
	.await;
	assert!(stored(&s).await.is_none(), "no ledger for a legacy Card");
	let store = &s.runtime.store;
	let mut seat = None;
	for run in
		aidash_server::database::test_root(async |outside| store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
	{
		let task = aidash_server::database::test_root(async |outside| {
			store.task(outside, &TEST_FIXTURE, run.task_id).await
		})
		.await
		.unwrap();
		if task.title == format!("{PAGES_QUEUE}/page-1/reader") {
			seat = Some(run.id);
		}
	}
	assert!(
		produced_by(&s, seat.expect("the reader's item Run"))
			.await
			.iter()
			.any(
				|text| text.starts_with("Aidash notice [topology_requested]")
					&& text.contains(r#""from":"reader""#)
					&& text.contains("pinned Topology")
					&& text.contains("Do not use request_reply or resolves")
			)
	);
}

/// 21. Bindings before Conductor Requests keep working beside the contract:
/// a legacy Conductor's team has no `conductor_ask` and its Topology Request
/// stays a legacy route, and no Card hands over to a legacy Conductor while
/// a request of the contract is open.
#[rstest::rstest]
#[case::legacy_binding(true)]
#[case::handover_guard(false)]
#[tokio::test]
async fn legacy_bindings_coexist_and_never_inherit_an_open_request(
	#[case] legacy: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_domain::tool::conductor::{DECISIONS_VERSION, ID};
	if legacy {
		let mut script = Script::team(&["a", "b"]);
		script.conductor = opening(&star_team(&["b"], "standard"));
		script.brain = Some(holding());
		script.member(
			"a",
			[call(
				"topology_request",
				json!({"reason":"Add a second reviewer."}),
			)],
		);
		let (s, shared) = open(&fixture, script).await;
		s.pin_conductor(DECISIONS_VERSION).await;
		drive(
			&s,
			"the legacy Topology Request reaches the Conductor",
			|| async { requests_mentioning_reason(&s, "Add a second reviewer.").await },
		)
		.await;
		assert!(
			!shared.lock().unwrap().tools["a"]
				.iter()
				.any(|tool| tool == "conductor_ask"),
			"a legacy Conductor's team has no conductor_ask"
		);
		assert!(stored(&s).await.is_none(), "no ledger for a legacy Card");
		return;
	}
	let mut script = Script::team(&["worker"]);
	script.conductor = replies([call("goal_propose", json!({"goal":"Check the report."}))]);
	script.brain = Some(holding());
	let (s, _shared) = open(&fixture, script).await;
	let (status, posted) = common::post(
		&s.app,
		&s.token,
		&format!("/api/threads/{}/topology/requests", s.thread),
		json!({"expected_revision":0,"document":document(),"changes":[],
			"reason":"Use one worker.","summary":"Use one worker."}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	until_holding(&s).await;
	let id = open_ids(&ledger(&s).await).remove(0);
	let aidash_server::authorization::identity::Actor::Subject(identity) =
		aidash_server::database::test_root(async |outside| {
			(aidash_server::authorization::Authorization {
				pool: s.runtime.store.pool.clone(),
			})
			.authenticate(outside, &s.token)
			.await
		})
		.await
		.unwrap()
	else {
		panic!("expected a subject");
	};
	let root = conductor(&s).await;
	let legacy: aidash_domain::registry::EntityRef =
		serde_json::from_value(json!({"id":ID,"version":DECISIONS_VERSION})).unwrap();
	let node = NodeAddress::derived(s.runtime.config.deployment.as_str(), "acme").to_string();
	let refused = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::execution::delegate(
			outside,
			&s.runtime,
			&identity,
			root.task_id,
			&node,
			&legacy,
		)
		.await
	})
	.await
	.expect_err("an open request never moves to a legacy Conductor");
	let text = refusal_words(&refused);
	assert!(text.contains("open Conductor Requests"), "{text}");
	assert!(text.contains(&id), "{text}");
	assert_eq!(
		conductor(&s).await.agent_version,
		aidash_domain::tool::conductor::VERSION
	);
}

/// 21. A `work_return` that leaves held work goes on at once: the receipt
/// parks nobody, and the next answer follows in the same Run. The return that
/// empties the seat parks it.
#[rstest::rstest]
#[tokio::test]
async fn a_return_that_leaves_held_work_goes_on_at_once(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let why = "Two leads share one helper that answers both.";
	let team = json!({
		"participants":[
			{"id":"a","agent":"research@1.0.0","why":why},
			{"id":"c","agent":"research@1.0.0","why":why},
			{"id":"h","agent":"research@1.0.0","why":why}
		],
		"threads":[
			{"id":"link-a","participants":["a","h"],"writers":["a","h"],
				"ask":[["a","h"]],"pass":[],"why":why},
			{"id":"link-c","participants":["c","h"],"writers":["c","h"],
				"ask":[["c","h"]],"pass":[],"why":why}
		],
		"entry_points":["a","c"],"exit_points":["a","c"],"why_entry_exit":why
	});
	/// The request ID in the notice above `ask`.
	fn request_of(text: &str, ask: &str) -> String {
		let text = unquoted(text);
		let at = text.find(ask).expect("the helper holds the Ask");
		let (_, named) = text[..at]
			.rsplit_once(r#""request_id":""#)
			.expect("a keyed Ask has a notice");
		named.split('"').next().unwrap().to_owned()
	}
	let answer = |ask: &'static str, content: &'static str| -> Turn {
		Box::new(move |text: &str| {
			call(
				"work_return",
				json!({"request_id":request_of(text, ask),"content":content}),
			)
		})
	};
	let mut script = Script::team(&["a", "c", "h"]);
	script.conductor = opening(&team);
	script.brain = Some(holding());
	for (lead, part) in [("a", "Check part A."), ("c", "Check part C.")] {
		script.member(
			lead,
			[
				call(
					"ask",
					json!({"thread":format!("link-{lead}"),"to":"h","content":part}),
				),
				call("work_return", json!({"content":"The part is checked."})),
			],
		);
	}
	// The helper waits on a person until both leads have asked.
	script.members.insert(
		"h".into(),
		VecDeque::from([
			fixed(ask_person("Which rule applies?")),
			answer("Check part A.", "Part A holds."),
			answer("Check part C.", "Part C holds."),
		]),
	);
	let (s, shared) = open(&fixture, script).await;
	drive(&s, "the helper holds both Asks", || async {
		for lead in ["a", "c"] {
			let asked = prompts(&shared, lead).len() == 1
				&& member_runs(&s, lead)
					.await
					.iter()
					.any(|run| run.phase() == RunPhase::Waiting);
			if !asked {
				return false;
			}
		}
		pending_human_request_matching(&s, "Which rule applies?")
			.await
			.is_some()
	})
	.await;
	let question = pending_human_request_matching(&s, "Which rule applies?")
		.await
		.unwrap();
	answer_human(&s, question, "The usual one.").await;
	// Nothing but the ceiling would wake a helper parked over its second Ask.
	drive(&s, "both leads read their answers", || async {
		[("a", "Part A holds."), ("c", "Part C holds.")]
			.into_iter()
			.all(|(lead, answer)| {
				prompts(&shared, lead)
					.iter()
					.any(|text| text.contains(answer))
			})
	})
	.await;
	let helpers = member_runs(&s, "h").await;
	let [helper] = helpers.as_slice() else {
		panic!("one Run answered both Asks: {}", helpers.len());
	};
	let returned = receipts(helper, "work_return");
	assert_eq!(returned.len(), 2, "{returned:?}");
	assert_eq!(returned[0]["team_wait"], false, "{returned:?}");
	assert!(returned[0].get("wait_seconds").is_none(), "{returned:?}");
	assert_eq!(returned[1]["team_wait"], true, "{returned:?}");
}

/// Record the assigned pages as images an accepted request showed `run`: the
/// state a rendered page and its vision request leave behind (ADR 0211).
async fn show_assigned_pages(s: &Scenario, run: &Run) {
	let images: Vec<PageImageSelection> = run
		.context
		.independent_pages
		.iter()
		.map(|(source, page)| {
			let MediaSourceRef::Drive { node, path } = source else {
				panic!("independent readings read a Drive file: {source:?}");
			};
			PageImageSelection {
				visual: None,
				origin: PageImageOrigin::Drive {
					node: node.clone(),
					path: path.clone(),
					entry_id: Uuid::nil(),
				},
				page_image: format!("png-{page}"),
				page: *page,
				source_digest: "original".into(),
			}
		})
		.collect();
	let mut context = run.context.clone();
	context.record_accepted_page_images(&images);
	let mut tx = begin_fixture_deployment(s.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let changed = sqlx::query("UPDATE task_executions SET context = $2 WHERE id = $1")
		.bind(run.id)
		.bind(serde_json::to_value(&context).unwrap())
		.execute(&mut *tx)
		.await
		.unwrap();
	assert_eq!(changed.rows_affected(), 1);
	tx.commit().await.unwrap();
}

/// 21. An independent reading with pages left goes on at once: each reader
/// commits its second page in the same Run right after the first. Only a
/// reader that finished before its peer waits.
#[rstest::rstest]
#[tokio::test]
async fn an_unfinished_reading_goes_on_at_once(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"drive","node":"able-oak-abcd1234","path":"books/book.pdf"});
	// Both readers are on the Pass route every item takes.
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = [1, 2]
		.map(|page| {
			json!({"kind":"independent_reading","source":source,"page":page,
				"participants":["reader","reviewer"]})
		})
		.into_iter()
		.collect();
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read the book."}
				]}),
			),
			say("The book is queued."),
		],
	);
	for seat in ["reader", "reviewer"] {
		script.seat(
			seat,
			"book",
			[1, 2].map(|page| {
				call(
					"work_return",
					json!({"content":format!("Page {page} says 120."),
						"independent_reading":{"source":source,"page":page}}),
				)
			}),
		);
	}
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	let readers = || async {
		let mut runs = aidash_server::database::test_root(async |outside| {
			s.runtime.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		runs.retain(|run| run.context.is_independent_reading());
		runs
	};
	drive(&s, "both readers are assigned", || async {
		readers().await.len() == 2
	})
	.await;
	let assigned = readers().await;
	for reader in &assigned {
		assert_eq!(reader.context.independent_pages.len(), 2);
		show_assigned_pages(&s, reader).await;
	}
	let committed = |id: Uuid| {
		let s = &s;
		async move { receipts(&run(s, id).await, "work_return") }
	};
	// A reader parked after its first page would never commit the second.
	drive(&s, "both readers commit both pages", || async {
		for reader in &assigned {
			if committed(reader.id).await.len() < 2 {
				return false;
			}
		}
		true
	})
	.await;
	let mut last = BTreeSet::new();
	for reader in &assigned {
		let receipts = committed(reader.id).await;
		assert_eq!(receipts[0]["status"], "more_pages", "{receipts:?}");
		last.insert(receipts[1]["status"].as_str().unwrap().to_owned());
	}
	assert_eq!(
		last,
		["all_released", "waiting_for_peers"]
			.map(String::from)
			.into()
	);
}

/// 11, 21. A reader whose Run ended before it read the Conductor's reply makes
/// its first reading again. The reply can tell what the other reader found, so
/// the new Run does not get it before its own reading is committed, and gets it
/// once right after that.
#[rstest::rstest]
#[tokio::test]
async fn a_reply_waits_until_the_successors_own_reading_is_committed(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"drive","node":"able-oak-abcd1234","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([
		{"kind":"independent_reading","source":source,"page":1,
			"participants":["reader","reviewer"]}
	]);
	let reading = |text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":1}}),
		)
	};
	let ask = |question: &str| call("conductor_ask", json!({"question":question}));
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read the book."}
				]}),
			),
			say("The book is queued."),
		],
	);
	// The provider refuses the request that carries the reply, so the
	// reader's first Run ends unread.
	script.seat(
		"reader",
		"book",
		[
			reading("The total is 120."),
			ask("Which total is right?"),
			http_failure(400, None),
			reading("The total is 120, read again."),
			call("pass", json!({"content":"The total is settled."})),
		],
	);
	// Its own open question keeps the other reader where it is.
	script.seat(
		"reviewer",
		"book",
		[
			reading("The total is 720."),
			ask("May I change the layout?"),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	let readers = || async {
		let mut runs = aidash_server::database::test_root(async |outside| {
			s.runtime.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		runs.retain(|run| run.context.is_independent_reading());
		runs
	};
	drive(&s, "both readers are assigned", || async {
		readers().await.len() == 2
	})
	.await;
	for reader in &readers().await {
		show_assigned_pages(&s, reader).await;
	}
	drive(&s, "both readers asked the Conductor", || async {
		stored(&s)
			.await
			.is_some_and(|stored| stored.open_requests == 2)
	})
	.await;
	until_holding(&s).await;
	let opened = ledger(&s).await;
	let question = opened
		.requests()
		.find(|request| request.text().contains("Which total is right?"))
		.expect("the reader's question");
	let (id, first) = (question.id().to_string(), origin_run(question));
	let (authority, root) = authority(&s).await;
	let answer = "The other reader found 720.";
	let replied = authority
		.team_call(
			&s.runtime,
			&root,
			"request_reply",
			json!({"request_id":id,"message":answer}),
			"answer-with-the-other-reading",
		)
		.await
		.unwrap();
	assert_eq!(replied["delivery"], "delivered", "{replied}");

	drive(&s, "the reader starts its reading again", || async {
		readers().await.iter().any(|run| run.id != first)
	})
	.await;
	let successor = readers()
		.await
		.into_iter()
		.find(|run| run.id != first)
		.unwrap();
	assert!(run(&s, first).await.phase().is_terminal());
	// Neither the bind nor the sweep hands the reply to an isolated reader.
	testing::reconcile_pass(&s.runtime).await.unwrap();
	assert!(replies_to(&s, successor.id).await.is_empty());
	assert_eq!(
		entry(&ledger(&s).await, &id).delivery(),
		Some(&DeliveryState::PendingDelivery)
	);

	show_assigned_pages(&s, &successor).await;
	drive(&s, "the released reader reads the reply", || async {
		receipts(&run(&s, successor.id).await, "work_return")
			.iter()
			.any(|receipt| receipt["status"] == "all_released")
			&& prompts(&shared, "reader/book")
				.last()
				.is_some_and(|text| text.contains(answer))
	})
	.await;
	for text in prompts(&shared, "reader/book") {
		assert!(
			!(text.contains("Independent first reading is active") && text.contains(answer)),
			"an isolated reader saw the other reading: {text}"
		);
	}
	testing::reconcile_pass(&s.runtime).await.unwrap();
	let received = replies_to(&s, successor.id).await;
	assert_eq!(received.len(), 1, "{received:?}");
	assert!(received[0].contains(answer), "{received:?}");
	assert!(matches!(
		entry(&ledger(&s).await, &id).delivery(),
		Some(DeliveryState::Delivered { run, .. }) if *run == successor.id
	));
}

/// Whether the Conductor read a Topology Request with `reason`.
async fn requests_mentioning_reason(s: &Scenario, reason: &str) -> bool {
	s.requests.lock().unwrap().iter().any(|request| {
		request["tools"].to_string().contains("goal_propose")
			&& request["messages"].to_string().contains(reason)
	})
}

async fn register_page_model_version(scenario: &Scenario, version: &str) {
	let f = &scenario.runtime;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut model = crate::common::registry_entry(&f.registry, &tenant, "model", "1.0.0").await;
	model.id = "page-model".into();
	model.version = version.into();
	model.config["modalities"] = json!(["text", "image"]);
	model.config["media_routes"] = json!([{
		"tag": format!("fixture/verified-{version}"),
		"formats": ["image/png"],
		"source": "fixture",
		"verified_at": chrono::Utc::now() - chrono::Duration::hours(1),
		"expires_at": chrono::Utc::now() + chrono::Duration::hours(1)
	}]);
	crate::common::register_entry(&f.registry, &tenant, model).await;
	let address = NodeAddress::derived(f.config.deployment.as_str(), "acme");
	let (status, approved) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":address.node,"approvals":[{"entry":{"id":"page-model","version":version},"expected_revision":0,"enabled":true}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
}

async fn update_run_context(s: &Scenario, run_id: Uuid, context: &aidash_domain::context::Context) {
	use reinhardt::query::{Alias, Expr, ExprTrait as _};
	let value = serde_json::to_value(context).unwrap();
	let mut tx = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let changed = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run_id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("context"), value)
				.and_where(Expr::col("id").eq(Expr::value(run_id)));
		},
	)
	.await
	.unwrap();
	assert_eq!(changed, 1);
	tx.commit().await.unwrap();
}

async fn show_reference_pages(s: &Scenario, run_id: Uuid, pages: &[u32], version: &str) {
	let current = run(s, run_id).await;
	let images: Vec<PageImageSelection> = pages
		.iter()
		.map(|page| PageImageSelection {
			visual: None,
			origin: PageImageOrigin::Reference {
				path: "books/book.pdf".into(),
			},
			page_image: format!("png-{page}-{version}"),
			page: *page,
			source_digest: version.into(),
		})
		.collect();
	let mut context = current.context.clone();
	context.record_accepted_page_images(&images);
	update_run_context(s, run_id, &context).await;
}

async fn expire_run_binding_routes(s: &Scenario, run_id: Uuid) {
	let current = run(s, run_id).await;
	let mut context = current.context.clone();
	let snapshot = context
		.binding_snapshot
		.as_mut()
		.expect("run has binding snapshot");
	let expired = (chrono::Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
	for resolved in &mut snapshot.definitions {
		if let Some(routes) = resolved
			.definition
			.config
			.get_mut("media_routes")
			.and_then(Value::as_array_mut)
		{
			for route in routes {
				route["expires_at"] = json!(expired);
			}
		}
	}
	assert!(!snapshot.model_reads_page_images());
	update_run_context(s, run_id, &context).await;
}

async fn make_task_wait_due(s: &Scenario, run_id: Uuid) {
	use reinhardt::query::{Alias, Expr, ExprTrait as _};
	let current = run(s, run_id).await;
	let past = Utc::now() - chrono::Duration::seconds(10);
	let mut state = current.state.clone();
	match &mut state {
		RunState::Waiting(wait) => match wait.as_mut() {
			WaitingState::TaskWait { wake_at, .. } => *wake_at = past,
			other => panic!("expected TaskWait on {run_id}, got {other:?}"),
		},
		other => panic!("expected Waiting on {run_id}, got {other:?}"),
	}
	let pending = aidash_domain::run_state::encode(&state, &current.recovery).unwrap();
	let mut tx = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let changed = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run_id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("pending"), pending)
				.and_where(Expr::col("id").eq(Expr::value(run_id)));
		},
	)
	.await
	.unwrap();
	assert_eq!(changed, 1);
	tx.commit().await.unwrap();
}

async fn set_run_control(s: &Scenario, run_id: Uuid, control: &str, source: &str) {
	use reinhardt::query::{Alias, Expr, ExprTrait as _};
	let mut tx = s.runtime.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let changed = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run_id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("control"), control)
				.value(Alias::new("control_source"), source)
				.value_expr(
					Alias::new("control_revision"),
					Expr::cust_with_values(
						"CASE WHEN control IS DISTINCT FROM ? THEN control_revision + 1 ELSE control_revision END",
						[Expr::value(control)],
					),
				)
				.value(Alias::new("lease_owner"), Option::<Uuid>::None)
				.and_where(Expr::col("id").eq(Expr::value(run_id)));
		},
	)
	.await
	.unwrap();
	assert_eq!(changed, 1);
	tx.commit().await.unwrap();
}

async fn pause_run_on_media_route(s: &Scenario, run_id: Uuid) {
	expire_run_binding_routes(s, run_id).await;
	set_run_control(s, run_id, "PAUSED", "system").await;
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO run_interventions (intervention_id, tenant, run_id, generation, state, kind, origin, protection, resolvers, detail) \
		 VALUES ($1, 'acme', $2, 1, 'open', 'media_route', 'system', 'none', '[\"conductor\"]'::jsonb, 'page image route unavailable')",
	)
	.bind(Uuid::new_v4())
	.bind(run_id)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn insert_core_operation(s: &Scenario, run_id: Uuid, state: &str) -> Uuid {
	let op_id = Uuid::new_v4();
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO core_operations (id, area_id, run_id, credential_id, tenant, principal, request_key, digest, kind, state, epoch, generation, revision, policy_revision, subjects, input, result) \
		 VALUES ($1, $2, $3, $4, 'acme', 'agent', $5, 'fixture', 'shell', $6, 1, 1, 1, 1, '[]'::jsonb, '{}'::jsonb, '{}'::jsonb)",
	)
	.bind(op_id)
	.bind(Uuid::new_v4())
	.bind(run_id)
	.bind(Uuid::new_v4())
	.bind(op_id.to_string())
	.bind(state)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	op_id
}

async fn complete_core_operation(s: &Scenario, op_id: Uuid) {
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	let changed = sqlx::query("UPDATE core_operations SET state = 'completed' WHERE id = $1")
		.bind(op_id)
		.execute(&mut *tx)
		.await
		.unwrap();
	assert_eq!(changed.rows_affected(), 1);
	tx.commit().await.unwrap();
}

async fn reader_run_for_seat(s: &Scenario, seat: &str) -> Option<Run> {
	let suffix = format!("/{seat}");
	for candidate in s.runtime.store.runs(&TEST_FIXTURE).await.unwrap() {
		if !candidate.context.is_independent_reading() {
			continue;
		}
		let task = s
			.runtime
			.store
			.task(&TEST_FIXTURE, candidate.task_id)
			.await
			.unwrap();
		if task.title.ends_with(&suffix) {
			return Some(candidate);
		}
	}
	None
}

#[rstest::rstest]
#[tokio::test]
async fn completed_reader_survives_route_expiry_and_failed_peer_recovers_without_charging_failure(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([{
		"kind":"independent_reading","source":source,"page":1,
		"participants":["reader","reviewer"]
	}]);
	let reading = |text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":1}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read page 1."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat("reader", "book", [reading("Reader v1 total is 120.")]);
	script.seat(
		"reviewer",
		"book",
		[reading("Reviewer fresh v1 total is 120.")],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	let readers = || async {
		let mut runs = s.runtime.store.runs(&TEST_FIXTURE).await.unwrap();
		runs.retain(|r| r.context.is_independent_reading());
		runs
	};
	drive(&s, "both readers are assigned", || async {
		readers().await.len() == 2
	})
	.await;
	let reader_run = reader_run_for_seat(&s, "reader").await.unwrap();
	let reviewer_run = reader_run_for_seat(&s, "reviewer").await.unwrap();
	// Keep reviewer idle until reader commits its independent reading.
	set_run_control(&s, reviewer_run.id, "PAUSED", "tenant").await;
	show_reference_pages(&s, reader_run.id, &[1], "v1").await;
	drive(&s, "reader commits its independent reading", || async {
		!receipts(&run(&s, reader_run.id).await, "work_return").is_empty()
	})
	.await;
	until_holding(&s).await;
	assert_eq!(
		receipts(&run(&s, reader_run.id).await, "work_return")[0]["status"],
		"waiting_for_peers"
	);

	// Expiring reader's route after commit must NOT hold, replace, or re-read reader.
	expire_run_binding_routes(&s, reader_run.id).await;
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(item["status"], "running", "{item}");
	assert!(item["wait_reason"].is_null(), "{item}");
	assert_eq!(readers().await.len(), 2);
	assert_eq!(
		run(&s, reader_run.id).await.context.accepted_page_images[0].source_digest,
		"v1"
	);

	// Separately fail reviewer's outstanding image route and recover through a validated successor.
	pause_run_on_media_route(&s, reviewer_run.id).await;
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(item["status"], "pending", "{item}");
	assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");
	let fenced_reader = run(&s, reader_run.id).await;
	assert_eq!(fenced_reader.control, RunControl::Paused);
	assert_eq!(
		fenced_reader.control_source,
		aidash_domain::ControlSource::System
	);
	assert!(fenced_reader.recovery.queue_hold_fenced);
	// Authorized HTTP Resume must be refused while the item is in Judgment Hold.
	let (status, refused) = common::request(
		&s.app,
		&s.token,
		"POST",
		&format!("/api/executions/{}/control", reader_run.id),
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(
		status, 409,
		"held sibling Resume must be refused: {refused}"
	);
	assert_eq!(run(&s, reader_run.id).await.control, RunControl::Paused);
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");

	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-image-model",
		)
		.await
		.unwrap();
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-after-image-repair",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(&s, "replacement reviewer starts", || async {
		readers()
			.await
			.iter()
			.any(|r| r.id != reader_run.id && r.id != reviewer_run.id)
	})
	.await;
	let replacement = readers()
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id && r.id != reviewer_run.id)
		.unwrap();
	// Only reviewer spawned a replacement reading; reader's original reading was preserved.
	assert_eq!(readers().await.len(), 3);
	// Once capacity is legally reacquired via queue_resume, normal user Pause/Resume
	// works normally on the successor Run.
	assert!(!replacement.recovery.queue_hold_fenced);
	let (status, paused) = common::request(
		&s.app,
		&s.token,
		"POST",
		&format!("/api/executions/{}/control", replacement.id),
		json!({"action":"pause"}),
	)
	.await;
	assert_eq!(status, 200, "{paused}");
	let (status, unpaused) = common::request(
		&s.app,
		&s.token,
		"POST",
		&format!("/api/executions/{}/control", replacement.id),
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(status, 200, "{unpaused}");
	assert_eq!(unpaused["control"], "ACTIVE");
	show_reference_pages(&s, replacement.id, &[1], "v1").await;
	drive(&s, "replacement reviewer commits fresh reading", || async {
		receipts(&run(&s, replacement.id).await, "work_return")
			.iter()
			.any(|r| r["status"] == "all_released")
	})
	.await;
	assert_eq!(
		receipts(&run(&s, reader_run.id).await, "work_return").len(),
		1
	);
	let card = s.card().await;
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

#[rstest::rstest]
#[tokio::test]
async fn image_hold_waits_for_active_sibling_external_operation_before_releasing_slot(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([{
		"kind":"independent_reading","source":source,"page":1,
		"participants":["reader","reviewer"]
	}]);
	let reading = |text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":1}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = replies([
		call("goal_propose", json!({"goal":"Process queue at limit 1."})),
		call("topology_apply", json!({"document":team.to_string()})),
		call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Set concurrency limit to 1?"}),
		),
		call("work_handoff", json!({"instruction":"Enqueue both books."})),
		say(IDLE),
	]);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book-1","instruction":"Read book 1."},
					{"item_id":"book-2","instruction":"Read book 2."}
				]}),
			),
			say("Queued both books."),
		],
	);
	script.seat("reader", "book-1", [reading("Book 1 reader text.")]);
	script.seat("reviewer", "book-1", [reading("Book 1 reviewer text.")]);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(
		&s,
		"Conductor pauses before handoff for limit=1",
		|| async {
			pending_human_request_matching(&s, "Set concurrency limit to 1?")
				.await
				.is_some()
		},
	)
	.await;
	let (status, body) = common::request(
		&s.app,
		&s.token,
		"PUT",
		&format!("/api/threads/{}/queues/{PAGES_QUEUE}/limit", s.thread),
		json!({"expected_revision":0,"max_concurrency":1,"why_limit":"Single slot barrier."}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let gate = pending_human_request_matching(&s, "Set concurrency limit to 1?")
		.await
		.unwrap();
	answer_human(&s, gate, "Proceed at limit 1.").await;

	let readers = || async {
		let mut runs = s.runtime.store.runs(&TEST_FIXTURE).await.unwrap();
		runs.retain(|r| r.context.is_independent_reading());
		runs
	};
	drive(&s, "book-1 starts both readers", || async {
		readers().await.len() == 2
	})
	.await;
	let reader_run = reader_run_for_seat(&s, "reader").await.unwrap();
	let reviewer_run = reader_run_for_seat(&s, "reviewer").await.unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	// Attach an in-flight external operation on sibling reader before reader parks.
	let active_op = insert_core_operation(&s, reader_run.id, "running").await;
	show_reference_pages(&s, reader_run.id, &[1], "v1").await;
	drive(
		&s,
		"reader commits page 1 while external op remains running",
		|| async { !receipts(&run(&s, reader_run.id).await, "work_return").is_empty() },
	)
	.await;
	// Evaluation pass must NOT release book-1's slot or admit book-2 while active_op is running.
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	let card = s.card().await;
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book-1")["status"],
		"running"
	);
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book-2")["status"],
		"pending"
	);
	assert_eq!(queue_summary(&card, PAGES_QUEUE)["running"], 1);

	// Once reader's external operation settles, book-1 enters Judgment Hold,
	// notifies the Conductor, and releases the slot so book-2 can start.
	complete_core_operation(&s, active_op).await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book-1")["status"],
		"pending"
	);
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book-1")["wait_reason"],
		"Judgment Hold"
	);
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book-2")["status"],
		"running"
	);
	assert_eq!(queue_summary(&card, PAGES_QUEUE)["running"], 1);
}

#[rstest::rstest]
#[tokio::test]
async fn sequential_preserved_page_withdrawals_extend_live_successor_assignments(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let ref_source = MediaSourceRef::Reference {
		path: "books/book.pdf".into(),
	};
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = [1, 2]
		.map(|page| {
			json!({"kind":"independent_reading","source":source,"page":page,
				"participants":["reader","reviewer"]})
		})
		.into_iter()
		.collect();
	let reading = |page: u32, text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":page}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read pages 1 and 2."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader",
		"book",
		[
			reading(1, "Reader v1 page 1."),
			reading(2, "Reader v1 page 2."),
			reading(1, "Reader successor v2 page 1."),
			reading(2, "Reader successor v2 page 2."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			reading(1, "Reviewer v2 page 1."),
			reading(2, "Reviewer v2 page 2."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	let readers = || async {
		let mut runs = s.runtime.store.runs(&TEST_FIXTURE).await.unwrap();
		runs.retain(|r| r.context.is_independent_reading());
		runs
	};
	drive(&s, "both initial readers start", || async {
		readers().await.len() == 2
	})
	.await;
	let reader_run = reader_run_for_seat(&s, "reader").await.unwrap();
	let reviewer_run = reader_run_for_seat(&s, "reviewer").await.unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	show_reference_pages(&s, reader_run.id, &[1, 2], "v1").await;
	drive(&s, "reader commits v1 pages 1 and 2", || async {
		receipts(&run(&s, reader_run.id).await, "work_return").len() == 2
	})
	.await;
	until_holding(&s).await;

	// Hold on reviewer's mismatch, repair reviewer to page-model@2.0.0, and resume.
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-model-multipage",
		)
		.await
		.unwrap();
	authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-multipage",
		)
		.await
		.unwrap();

	drive(&s, "replacement reviewer spawns", || async {
		readers()
			.await
			.iter()
			.any(|r| r.id != reader_run.id && r.id != reviewer_run.id)
	})
	.await;
	let succ_reviewer = readers()
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id && r.id != reviewer_run.id)
		.unwrap();
	// Show v2 pages 1 and 2 to succ_reviewer, drive exactly its page-1 submission,
	// then pause succ_reviewer while the evaluator spawns succ_reader assigned only page 1.
	show_reference_pages(&s, succ_reviewer.id, &[1, 2], "v2").await;
	drive(&s, "reviewer withdraws page 1", || async {
		!receipts(&run(&s, succ_reviewer.id).await, "work_return").is_empty()
	})
	.await;
	set_run_control(&s, succ_reviewer.id, "PAUSED", "tenant").await;
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	assert_eq!(readers().await.len(), 4);
	let succ_reader = readers()
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id && r.id != reviewer_run.id && r.id != succ_reviewer.id)
		.unwrap();
	assert_eq!(
		succ_reader.context.independent_pages,
		vec![(ref_source.clone(), 1)]
	);
	// Pause succ_reader while succ_reviewer submits v2 page 2, withdrawing page 2
	// against the live successor Run.
	set_run_control(&s, succ_reader.id, "PAUSED", "tenant").await;
	set_run_control(&s, succ_reviewer.id, "ACTIVE", "tenant").await;
	drive(
		&s,
		"reviewer submits v2 page 2 and withdraws preserved page 2",
		|| async { receipts(&run(&s, succ_reviewer.id).await, "work_return").len() == 2 },
	)
	.await;
	let extended = run(&s, succ_reader.id).await;
	assert!(
		extended
			.context
			.independent_pages
			.contains(&(ref_source.clone(), 1))
			&& extended
				.context
				.independent_pages
				.contains(&(ref_source.clone(), 2)),
		"live successor independent_pages must include both withdrawn pages: {:?}",
		extended.context.independent_pages
	);

	// Unpause succ_reader, show both v2 pages, and confirm it commits both to AllReleased.
	show_reference_pages(&s, succ_reader.id, &[1, 2], "v2").await;
	set_run_control(&s, succ_reader.id, "ACTIVE", "tenant").await;
	drive(
		&s,
		"successor reader commits both withdrawn pages",
		|| async {
			receipts(&run(&s, succ_reader.id).await, "work_return")
				.iter()
				.any(|r| r["status"] == "all_released")
		},
	)
	.await;
}

#[rstest::rstest]
#[tokio::test]
async fn stale_worker_wait_save_preserves_host_assigned_and_released_independent_pages(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let ref_source = MediaSourceRef::Reference {
		path: "books/book.pdf".into(),
	};
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = [1, 2]
		.map(|page| {
			json!({"kind":"independent_reading","source":source,"page":page,
				"participants":["reader","reviewer"]})
		})
		.into_iter()
		.collect();
	let reading = |page: u32, text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":page}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read pages 1 and 2."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader",
		"book",
		[
			reading(1, "Reader v1 page 1."),
			reading(2, "Reader v1 page 2."),
			reading(1, "Reader successor v2 page 1."),
			reading(2, "Reader successor v2 page 2."),
			say("Reader done after release."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			reading(1, "Reviewer v2 page 1."),
			reading(2, "Reviewer v2 page 2."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	let readers = || async {
		let mut runs = s.runtime.store.runs(&TEST_FIXTURE).await.unwrap();
		runs.retain(|r| r.context.is_independent_reading());
		runs
	};
	drive(&s, "both initial readers start", || async {
		readers().await.len() == 2
	})
	.await;
	let reader_run = reader_run_for_seat(&s, "reader").await.unwrap();
	let reviewer_run = reader_run_for_seat(&s, "reviewer").await.unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	show_reference_pages(&s, reader_run.id, &[1, 2], "v1").await;
	drive(&s, "reader commits v1 pages 1 and 2", || async {
		receipts(&run(&s, reader_run.id).await, "work_return").len() == 2
	})
	.await;
	until_holding(&s).await;

	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-stale-save",
		)
		.await
		.unwrap();
	authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-stale-save",
		)
		.await
		.unwrap();
	drive(&s, "replacement reviewer spawns", || async {
		readers()
			.await
			.iter()
			.any(|r| r.id != reader_run.id && r.id != reviewer_run.id)
	})
	.await;
	let succ_reviewer = readers()
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id && r.id != reviewer_run.id)
		.unwrap();
	show_reference_pages(&s, succ_reviewer.id, &[1, 2], "v2").await;
	drive(&s, "reviewer withdraws page 1", || async {
		!receipts(&run(&s, succ_reviewer.id).await, "work_return").is_empty()
	})
	.await;
	set_run_control(&s, succ_reviewer.id, "PAUSED", "tenant").await;
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	let succ_reader = readers()
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id && r.id != reviewer_run.id && r.id != succ_reviewer.id)
		.unwrap();
	show_reference_pages(&s, succ_reader.id, &[1, 2], "v2").await;

	// Claim succ_reader with a live worker lease holding the stale `[page 1]` Context
	// before succ_reviewer withdraws page 2 and host calls `readings::assign_page`.
	set_run_control(&s, s.run, "PAUSED", "tenant").await;
	let token_a = Uuid::new_v4();
	let mut stale_a = s
		.runtime
		.store
		.lease_run(token_a, 60)
		.await
		.unwrap()
		.expect("succ_reader must be leasable");
	assert_eq!(stale_a.id, succ_reader.id);
	assert_eq!(
		stale_a.context.independent_pages,
		vec![(ref_source.clone(), 1)]
	);

	// Unpause succ_reviewer while token_a holds succ_reader's live lease; reviewer
	// withdraws page 2, extending DB `independent_pages` to `[page 1, page 2]`.
	set_run_control(&s, succ_reviewer.id, "ACTIVE", "tenant").await;
	drive(
		&s,
		"reviewer withdraws page 2 while succ_reader holds stale lease",
		|| async { receipts(&run(&s, succ_reviewer.id).await, "work_return").len() == 2 },
	)
	.await;

	// Unblock succ_reader's stale leased TaskWait save (holding only `[page 1]`).
	stale_a.state = RunState::Waiting(Box::new(WaitingState::TaskWait {
		wake_at: Utc::now() + chrono::Duration::seconds(60),
		cursor: stale_a.recovery.thread_event_cursor.unwrap_or(0),
		resume: aidash_domain::run_state::ResumeState::Thinking(Default::default()),
	}));
	let saved_a = s
		.runtime
		.store
		.save_run(
			&TEST_FIXTURE,
			&stale_a,
			token_a,
			aidash_domain::run_state::RunEventKind::WaitingForThread,
		)
		.await
		.unwrap();
	for observed in [&saved_a, &run(&s, succ_reader.id).await] {
		assert!(
			observed
				.context
				.independent_pages
				.contains(&(ref_source.clone(), 1))
				&& observed
					.context
					.independent_pages
					.contains(&(ref_source.clone(), 2)),
			"stale worker TaskWait save must preserve host-assigned independent_pages: {:?}",
			observed.context.independent_pages
		);
	}
	let succ_inputs: Vec<String> = s
		.runtime
		.store
		.run_inputs(&TEST_FIXTURE, succ_reader.id)
		.await
		.unwrap()
		.into_iter()
		.map(|input| input.content)
		.collect();
	assert!(
		!succ_inputs.iter().any(|text| {
			text.contains("Read pages 1 and 2.")
				|| text.contains("Reviewer v2 page 1.")
				|| text.contains("Reviewer v2 page 2.")
		}),
		"ordinary item or peer content must not leak to succ_reader before AllReleased: {succ_inputs:?}"
	);

	// Drive succ_reader through the actual independent-reading tool to AllReleased.
	set_run_control(&s, s.run, "ACTIVE", "tenant").await;
	drive(
		&s,
		"succ_reader submits both pages and reaches AllReleased",
		|| async {
			receipts(&run(&s, succ_reader.id).await, "work_return")
				.iter()
				.any(|r| r["status"] == "all_released")
		},
	)
	.await;
	assert!(
		run(&s, succ_reader.id)
			.await
			.context
			.independent_pages
			.is_empty(),
		"AllReleased must clear DB independent_pages"
	);

	// Also prove explicit isolation release survives a stale worker save carrying
	// pre-release `independent_pages`.
	for other in s.runtime.store.runs(&TEST_FIXTURE).await.unwrap() {
		if other.id != succ_reader.id && !other.phase().is_terminal() {
			set_run_control(&s, other.id, "PAUSED", "tenant").await;
		}
	}
	let token_rel = Uuid::new_v4();
	let mut stale_rel = s
		.runtime
		.store
		.lease_run(token_rel, 60)
		.await
		.unwrap()
		.expect("released succ_reader must be leasable");
	assert_eq!(stale_rel.id, succ_reader.id);
	stale_rel.context.independent_pages = vec![(ref_source.clone(), 1)];
	stale_rel.state = RunState::Waiting(Box::new(WaitingState::TaskWait {
		wake_at: Utc::now() + chrono::Duration::seconds(60),
		cursor: stale_rel.recovery.thread_event_cursor.unwrap_or(0),
		resume: aidash_domain::run_state::ResumeState::Thinking(Default::default()),
	}));
	let saved_rel = s
		.runtime
		.store
		.save_run(
			&TEST_FIXTURE,
			&stale_rel,
			token_rel,
			aidash_domain::run_state::RunEventKind::WaitingForThread,
		)
		.await
		.unwrap();
	assert!(
		saved_rel.context.independent_pages.is_empty()
			&& run(&s, succ_reader.id)
				.await
				.context
				.independent_pages
				.is_empty(),
		"stale worker save must not resurrect released independent_pages"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn image_hold_durably_fences_due_waiting_sibling_before_and_after_slot_release(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([{
		"kind":"independent_reading","source":source,"page":1,
		"participants":["reader","reviewer"]
	}]);
	let reading = |text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":1}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = replies([
		call("goal_propose", json!({"goal":"Process queue at limit 1."})),
		call("topology_apply", json!({"document":team.to_string()})),
		call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Set concurrency limit to 1?"}),
		),
		call("work_handoff", json!({"instruction":"Enqueue both books."})),
		say(IDLE),
	]);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book-1","instruction":"Read book 1."},
					{"item_id":"book-2","instruction":"Read book 2."}
				]}),
			),
			say("Queued both books."),
		],
	);
	script.seat("reader", "book-1", [reading("Book 1 reader text.")]);
	script.seat("reviewer", "book-1", [reading("Book 1 reviewer text.")]);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(
		&s,
		"Conductor pauses before handoff for limit=1",
		|| async {
			pending_human_request_matching(&s, "Set concurrency limit to 1?")
				.await
				.is_some()
		},
	)
	.await;
	let (status, body) = common::request(
		&s.app,
		&s.token,
		"PUT",
		&format!("/api/threads/{}/queues/{PAGES_QUEUE}/limit", s.thread),
		json!({"expected_revision":0,"max_concurrency":1,"why_limit":"Single slot barrier."}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let gate = pending_human_request_matching(&s, "Set concurrency limit to 1?")
		.await
		.unwrap();
	answer_human(&s, gate, "Proceed at limit 1.").await;

	let readers = || async {
		let mut runs = s.runtime.store.runs(&TEST_FIXTURE).await.unwrap();
		runs.retain(|r| r.context.is_independent_reading());
		runs
	};
	drive(&s, "book-1 starts both readers", || async {
		readers().await.len() == 2
	})
	.await;
	let reader_run = reader_run_for_seat(&s, "reader").await.unwrap();
	let reviewer_run = reader_run_for_seat(&s, "reviewer").await.unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	show_reference_pages(&s, reader_run.id, &[1], "v1").await;
	drive(&s, "reader commits page 1 and enters TaskWait", || async {
		!receipts(&run(&s, reader_run.id).await, "work_return").is_empty()
	})
	.await;
	until_holding(&s).await;

	// Make sibling reader's TaskWait immediately due.
	make_task_wait_due(&s, reader_run.id).await;

	// Order A: worker claims due sibling before JudgmentHold; slot MUST NOT be released.
	set_run_control(&s, s.run, "PAUSED", "tenant").await;
	let token = Uuid::new_v4();
	let mut claimed = s
		.runtime
		.store
		.lease_run(token, 60)
		.await
		.unwrap()
		.expect("due TaskWait sibling must be claimable before hold");
	assert_eq!(claimed.id, reader_run.id);
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	let card = s.card().await;
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book-1")["status"],
		"running"
	);
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book-2")["status"],
		"pending"
	);
	assert_eq!(queue_summary(&card, PAGES_QUEUE)["running"], 1);

	// Release sibling back into an unleased, immediately due ACTIVE TaskWait.
	claimed.state = RunState::Waiting(Box::new(WaitingState::TaskWait {
		wake_at: Utc::now() - chrono::Duration::seconds(10),
		cursor: claimed.recovery.thread_event_cursor.unwrap_or(0),
		resume: aidash_domain::run_state::ResumeState::Thinking(Default::default()),
	}));
	s.runtime
		.store
		.save_run(
			&TEST_FIXTURE,
			&claimed,
			token,
			aidash_domain::run_state::RunEventKind::WaitingForThread,
		)
		.await
		.unwrap();
	set_run_control(&s, s.run, "ACTIVE", "tenant").await;

	// Order B: JudgmentHold durably pauses the due sibling before releasing book-1's
	// slot so book-2 can run while activation can NEVER claim book-1's sibling after commit.
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book-1")["status"],
		"pending"
	);
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book-1")["wait_reason"],
		"Judgment Hold"
	);
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book-2")["status"],
		"running"
	);
	assert_eq!(queue_summary(&card, PAGES_QUEUE)["running"], 1);
	let fenced = run(&s, reader_run.id).await;
	assert_eq!(fenced.control, RunControl::Paused);
	assert_eq!(fenced.control_source, aidash_domain::ControlSource::System);
	assert!(fenced.lease_owner.is_none());
	assert!(fenced.recovery.queue_hold_fenced);
	let fenced_reviewer = run(&s, reviewer_run.id).await;
	assert!(fenced_reviewer.recovery.queue_hold_fenced);

	// Authorized HTTP Resume on either the healthy sibling OR the blocked reader
	// must be refused (409 Conflict) while book-2 occupies capacity 1.
	for held_run in [reader_run.id, reviewer_run.id] {
		let (status, body) = common::request(
			&s.app,
			&s.token,
			"POST",
			&format!("/api/executions/{held_run}/control"),
			json!({"action":"resume"}),
		)
		.await;
		assert_eq!(
			status, 409,
			"HTTP Resume must not bypass JudgmentHold capacity fence on {held_run}: {body}"
		);
	}
	assert_eq!(run(&s, reader_run.id).await.control, RunControl::Paused);
	assert_eq!(run(&s, reader_run.id).await.revision, fenced.revision);

	// Pause all non-book-1 active runs and prove activation cannot claim book-1's
	// due sibling or blocked reader even after the slot release committed.
	for other in s.runtime.store.runs(&TEST_FIXTURE).await.unwrap() {
		if other.id != reader_run.id && other.id != reviewer_run.id && !other.phase().is_terminal()
		{
			set_run_control(&s, other.id, "PAUSED", "tenant").await;
		}
	}
	assert!(
		s.runtime
			.store
			.lease_run(Uuid::new_v4(), 60)
			.await
			.unwrap()
			.is_none(),
		"held item's fenced due sibling must not be claimable after slot release"
	);
	assert_eq!(run(&s, reader_run.id).await.revision, fenced.revision);
}

#[rstest::rstest]
#[tokio::test]
async fn image_hold_recovers_when_multiple_readers_enter_media_route_pauses(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([{
		"kind":"independent_reading","source":source,"page":1,
		"participants":["reader","reviewer"]
	}]);
	let reading = |text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":1}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book-1","instruction":"Read book 1."}
				]}),
			),
			say("Queued book 1."),
		],
	);
	script.seat("reader", "book-1", [reading("Reader replacement page 1.")]);
	script.seat(
		"reviewer",
		"book-1",
		[reading("Reviewer replacement page 1.")],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	let readers = || async {
		let mut runs = s.runtime.store.runs(&TEST_FIXTURE).await.unwrap();
		runs.retain(|r| r.context.is_independent_reading());
		runs
	};
	drive(&s, "both readers start", || async {
		readers().await.len() == 2
	})
	.await;
	let reader_run = reader_run_for_seat(&s, "reader").await.unwrap();
	let reviewer_run = reader_run_for_seat(&s, "reviewer").await.unwrap();

	// Both independent readers enter system-owned MediaRoute pauses while still
	// Working, before either commits its reading.
	pause_run_on_media_route(&s, reader_run.id).await;
	pause_run_on_media_route(&s, reviewer_run.id).await;
	assert!(receipts(&run(&s, reader_run.id).await, "work_return").is_empty());
	assert!(receipts(&run(&s, reviewer_run.id).await, "work_return").is_empty());
	until_holding(&s).await;

	// Hold admission must recognize both safely image-blocked readers, enter
	// Judgment Hold, notify the Conductor, and release the queue slot.
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book-1");
	assert_eq!(item["status"], "pending", "{item}");
	assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");
	assert_eq!(queue_summary(&card, PAGES_QUEUE)["running"], 0);

	// Repair both readers to page-model@2.0.0 and resume via migration.
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][1]["model"] = json!("page-model@2.0.0");
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-both-image-readers",
		)
		.await
		.unwrap();
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-both-image-readers",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(&s, "both replacement readers spawn", || async {
		readers()
			.await
			.iter()
			.filter(|r| r.id != reader_run.id && r.id != reviewer_run.id)
			.count() == 2
	})
	.await;
	let replacements: Vec<_> = readers()
		.await
		.into_iter()
		.filter(|r| r.id != reader_run.id && r.id != reviewer_run.id)
		.collect();
	for replacement in &replacements {
		show_reference_pages(&s, replacement.id, &[1], "v1").await;
	}
	drive(
		&s,
		"both replacement readers commit to AllReleased",
		|| async {
			for replacement in &replacements {
				if receipts(&run(&s, replacement.id).await, "work_return")
					.iter()
					.any(|r| r["status"] == "all_released")
				{
					return true;
				}
			}
			false
		},
	)
	.await;
	let card = s.card().await;
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

async fn item_seat_runs(s: &Scenario, item: &str, seat: &str) -> Vec<Run> {
	let title = format!("{PAGES_QUEUE}/{item}/{seat}");
	let mut matched = Vec::new();
	for candidate in s.runtime.store.runs(&TEST_FIXTURE).await.unwrap() {
		let task = s
			.runtime
			.store
			.task(&TEST_FIXTURE, candidate.task_id)
			.await
			.unwrap();
		if task.title == title {
			matched.push(candidate);
		}
	}
	matched
}

#[rstest::rstest]
#[tokio::test]
async fn unrelated_media_route_after_all_released_preserves_original_first_reading_without_duplicate_inference(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([{
		"kind":"independent_reading","source":source,"page":1,
		"participants":["reader","reviewer"]
	}]);
	let reading = |text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":1}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read page 1 and continue ordinary work."}
				]}),
			),
			say("Queued book."),
		],
	);
	// Turn 1: independent reading p1. Turn 2 (after AllReleased, on the migrated successor):
	// ordinary pass to reviewer WITHOUT repeating p1 independent_reading.
	script.seat(
		"reader",
		"book",
		[
			reading("Reader original v1 page 1."),
			call(
				"pass",
				json!({"content":"Reader continued ordinary work after recovery."}),
			),
			say("Reader finished."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			reading("Reviewer original v1 page 1."),
			call(
				"pass",
				json!({"content":"Reviewer finished comparison for collector."}),
			),
			say("Reviewer finished."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(&s, "both readers start", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
			&& item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reader_run = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	show_reference_pages(&s, reader_run.id, &[1], "v1").await;
	show_reference_pages(&s, reviewer_run.id, &[1], "v1").await;

	// Drive reader first (while reviewer is paused), then unpause reviewer so
	// reviewer deterministically triggers AllReleased while reader's ordinary
	// continuation hits an unrelated MediaRoute.
	set_run_control(&s, reviewer_run.id, "PAUSED", "tenant").await;
	drive(&s, "reader commits p1", || async {
		!receipts(&run(&s, reader_run.id).await, "work_return").is_empty()
	})
	.await;
	set_run_control(&s, reader_run.id, "PAUSED", "tenant").await;
	set_run_control(&s, reviewer_run.id, "ACTIVE", "tenant").await;
	drive(
		&s,
		"reviewer commits p1 and triggers AllReleased",
		|| async {
			receipts(&run(&s, reviewer_run.id).await, "work_return")
				.iter()
				.any(|r| r["status"] == "all_released")
		},
	)
	.await;
	// Park reviewer in an unleased TaskWait (awaiting reader's pass) while reader's
	// ordinary continuation hits an unrelated MediaRoute pause after AllReleased.
	set_run_control(&s, s.run, "PAUSED", "tenant").await;
	let rev_token = Uuid::new_v4();
	let mut leased_reviewer = s
		.runtime
		.store
		.lease_run(rev_token, 60)
		.await
		.unwrap()
		.expect("reviewer must be leasable after AllReleased");
	assert_eq!(leased_reviewer.id, reviewer_run.id);
	leased_reviewer.state = RunState::Waiting(Box::new(WaitingState::TaskWait {
		wake_at: Utc::now() + chrono::Duration::seconds(300),
		cursor: leased_reviewer.recovery.thread_event_cursor.unwrap_or(0),
		resume: aidash_domain::run_state::ResumeState::Thinking(Default::default()),
	}));
	s.runtime
		.store
		.save_run(
			&TEST_FIXTURE,
			&leased_reviewer,
			rev_token,
			aidash_domain::run_state::RunEventKind::WaitingForThread,
		)
		.await
		.unwrap();
	set_run_control(&s, s.run, "ACTIVE", "tenant").await;
	pause_run_on_media_route(&s, reader_run.id).await;
	until_holding(&s).await;

	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(item["status"], "pending", "{item}");
	assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");

	// Upgrade reader to page-model@2.0.0 and resume via migration.
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][1]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-unrelated-media-route",
		)
		.await
		.unwrap();
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-unrelated-media-route",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(
		&s,
		"reader successor spawns for ordinary continuation",
		|| async {
			item_seat_runs(&s, "book", "reader")
				.await
				.iter()
				.any(|r| r.id != reader_run.id)
		},
	)
	.await;
	let succ_reader = item_seat_runs(&s, "book", "reader")
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id)
		.unwrap();
	// Original p1 receipt was preserved, so the successor starts WITHOUT independent_pages
	// and does not repeat p1 independent-reading inference.
	assert!(
		succ_reader.context.independent_pages.is_empty(),
		"successor must not re-assign already-satisfied p1: {:?}",
		succ_reader.context.independent_pages
	);

	// Complete ordinary work and verify judgment evidence assembly accepts the
	// preserved original p1 receipt from reader_run.id.
	drive(
		&s,
		"book completes with preserved original p1 receipt",
		|| async {
			let card = s.card().await;
			item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
		},
	)
	.await;
	assert_eq!(
		receipts(&run(&s, reader_run.id).await, "work_return").len(),
		1,
		"original p1 receipt must remain on reader_run"
	);
	assert!(
		receipts(&run(&s, succ_reader.id).await, "work_return").is_empty(),
		"successor must not perform duplicate p1 independent_reading work_return"
	);
	let card = s.card().await;
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

#[rstest::rstest]
#[tokio::test]
async fn image_recovery_preserves_completed_standalone_page_image_evidence_across_migration(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the reviewed page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([
		{"kind":"page_image","source":source,"page":1,"participant":"reader"},
		{"kind":"page_image","source":source,"page":1,"participant":"reviewer"}
	]);
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect page 1 image."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader",
		"book",
		[
			call("pass", json!({"content":"Reader inspected page 1."})),
			say("Reader done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			call("pass", json!({"content":"Reviewer inspected page 1."})),
			say("Reviewer done."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(&s, "reader starts", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
	})
	.await;
	let reader_run = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	show_reference_pages(&s, reader_run.id, &[1], "v1").await;
	// Reader accepts page 1 and passes to reviewer, spawning reviewer; pause
	// reviewer on MediaRoute immediately before it executes, then let reader finish.
	drive(&s, "reader passes and reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	drive(&s, "reader completes", || async {
		run(&s, reader_run.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;

	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(item["status"], "pending", "{item}");
	assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");

	// Upgrade reviewer to page-model@2.0.0 and migrate.
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-standalone-page-image",
		)
		.await
		.unwrap();
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-standalone-page-image",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(&s, "replacement reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer")
			.await
			.iter()
			.any(|r| r.id != reviewer_run.id)
	})
	.await;
	// Completed reader did NOT need to respawn; its standalone PageImage provenance is preserved.
	assert_eq!(item_seat_runs(&s, "book", "reader").await.len(), 1);
	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	show_reference_pages(&s, succ_reviewer.id, &[1], "v1").await;

	// Complete the item and prove judge::evidence::assemble accepts both reader's
	// preserved standalone PageImage and succ_reviewer's PageImage.
	drive(
		&s,
		"book completes with preserved PageImage evidence",
		|| async {
			let card = s.card().await;
			item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
		},
	)
	.await;
	let card = s.card().await;
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

#[rstest::rstest]
#[case::assembles_both_origins(false)]
#[case::fails_closed_when_earlier_origin_revoked(true)]
#[tokio::test]
async fn repeated_image_recovery_retains_both_historical_reader_origins_and_fails_closed_on_revocation(
	#[case] revoke_original: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let ref_source = MediaSourceRef::Reference {
		path: "books/book.pdf".into(),
	};
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared pages to collector"});
	team["load_balancing"][0]["evidence_requirements"] = [1, 2]
		.map(|page| {
			json!({"kind":"independent_reading","source":source,"page":page,
				"participants":["reader","reviewer"]})
		})
		.into_iter()
		.collect();
	let reading = |page: u32, text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":page}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read pages 1 and 2."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader",
		"book",
		[
			reading(1, "Reader v1 page 1."),
			reading(2, "Reader v1 page 2."),
			reading(1, "Reader v2 page 1 on attempt 2."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			reading(1, "Reviewer v2 page 1 on attempt 2."),
			reading(1, "Reviewer v2 page 1 on attempt 3."),
			reading(2, "Reviewer v1 page 2 on attempt 3."),
			call(
				"pass",
				json!({"content":"Reviewer finished comparing pages 1 and 2."}),
			),
			say("Reviewer done."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(&s, "both initial readers start", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
			&& item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reader_run = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	show_reference_pages(&s, reader_run.id, &[1, 2], "v1").await;
	drive(&s, "reader commits v1 pages 1 and 2", || async {
		receipts(&run(&s, reader_run.id).await, "work_return").len() == 2
	})
	.await;
	until_holding(&s).await;

	// First recovery: upgrade reviewer to page-model@2.0.0 and migrate.
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired_v2 = team.clone();
	repaired_v2["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired_v2.to_string()}),
			"repair-reviewer-v2-repeated",
		)
		.await
		.unwrap();
	authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-v2-repeated",
		)
		.await
		.unwrap();
	drive(&s, "attempt-2 reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer")
			.await
			.iter()
			.any(|r| r.id != reviewer_run.id)
	})
	.await;
	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	// Attempt 2: succ_reviewer submits v2 page 1 (withdrawing only page 1), then
	// pauses while succ_reader re-reads ONLY page 1 and preserves reader_run's page 2.
	show_reference_pages(&s, succ_reviewer.id, &[1], "v2").await;
	drive(&s, "succ_reviewer withdraws page 1", || async {
		!receipts(&run(&s, succ_reviewer.id).await, "work_return").is_empty()
	})
	.await;
	set_run_control(&s, succ_reviewer.id, "PAUSED", "tenant").await;
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	let succ_reader = item_seat_runs(&s, "book", "reader")
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id)
		.expect("succ_reader must spawn for withdrawn page 1");
	assert_eq!(
		succ_reader.context.independent_pages,
		vec![(ref_source.clone(), 1)]
	);
	show_reference_pages(&s, succ_reader.id, &[1], "v2").await;
	drive(&s, "succ_reader commits v2 page 1", || async {
		!receipts(&run(&s, succ_reader.id).await, "work_return").is_empty()
	})
	.await;

	// Second recovery: succ_reviewer hits MediaRoute before committing page 2.
	pause_run_on_media_route(&s, succ_reviewer.id).await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(item["status"], "pending", "{item}");
	assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");

	register_page_model_version(&s, "3.0.0").await;
	let mut repaired_v3 = repaired_v2.clone();
	repaired_v3["participants"][2]["model"] = json!("page-model@3.0.0");
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":2,"document":repaired_v3.to_string()}),
			"repair-reviewer-v3-repeated",
		)
		.await
		.unwrap();
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-v3-repeated",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(&s, "attempt-3 reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer")
			.await
			.iter()
			.any(|r| r.id != reviewer_run.id && r.id != succ_reviewer.id)
	})
	.await;
	// Reader already holds v2 page 1 (on succ_reader) and v1 page 2 (on reader_run),
	// so attempt 3 MUST NOT spawn a third reader Run.
	assert_eq!(
		item_seat_runs(&s, "book", "reader").await.len(),
		2,
		"reader must not re-spawn on attempt 3"
	);
	let succ_reviewer_2 = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id && r.id != succ_reviewer.id)
		.unwrap();
	show_reference_pages(&s, succ_reviewer_2.id, &[1], "v2").await;
	show_reference_pages(&s, succ_reviewer_2.id, &[2], "v1").await;

	if revoke_original {
		// Revoke the earlier attempt-1 origin (reader_run, source of page 2) before
		// judgment runs; judge::evidence::assemble must verify every preserved origin
		// and fail closed into Judgment Hold instead of completing the item.
		let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
		sqlx::query("SET LOCAL aidash.scope = 'deployment'")
			.execute(&mut *tx)
			.await
			.unwrap();
		sqlx::query(
			"INSERT INTO egress_run_revocations (run_id, tenant, revoked_at, reason) \
			 VALUES ($1, 'acme', now(), 'read_refused')",
		)
		.bind(reader_run.id)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	drive(
		&s,
		"attempt-3 reviewer commits matching v2 page 1 and v1 page 2 to AllReleased",
		|| async {
			receipts(&run(&s, succ_reviewer_2.id).await, "work_return")
				.iter()
				.any(|r| r["status"] == "all_released")
		},
	)
	.await;
	assert_eq!(
		item_seat_runs(&s, "book", "reader").await.len(),
		2,
		"no duplicate reader inference during attempt 3"
	);

	if revoke_original {
		drive(
			&s,
			"judge fails closed into Judgment Hold on revoked attempt-1 origin",
			|| async {
				let card = s.card().await;
				let item = item_record(&card, PAGES_QUEUE, "book");
				item["status"] == "pending" && item["wait_reason"] == "Judgment Hold"
			},
		)
		.await;
		let card = s.card().await;
		let item = item_record(&card, PAGES_QUEUE, "book");
		assert_ne!(item["status"], "completed", "{item}");
		assert!(
			!item["history"]
				.as_array()
				.unwrap()
				.iter()
				.any(|ev| ev["operation"] == "deliver"),
			"{item}"
		);
	} else {
		drive(
			&s,
			"book completes assembling both historical reader origins",
			|| async {
				let card = s.card().await;
				item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
			},
		)
		.await;
		let card = s.card().await;
		let q = queue_summary(&card, PAGES_QUEUE);
		assert_eq!(q["circuit_broken"], false, "{q}");
		assert_eq!(q["failed"], 0, "{q}");
	}
}

#[rstest::rstest]
#[tokio::test]
async fn image_recovery_with_added_independent_page_restarts_finished_reader_for_new_page_only(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let ref_source = MediaSourceRef::Reference {
		path: "books/book.pdf".into(),
	};
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared pages to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([{
		"kind":"independent_reading","source":source,"page":1,
		"participants":["reader","reviewer"]
	}]);
	let reading = |page: u32, text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":page}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read required pages."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader",
		"book",
		[
			reading(1, "Reader v1 page 1."),
			reading(2, "Reader successor v1 page 2 only."),
			call("pass", json!({"content":"Reader finished pages 1 and 2."})),
			say("Reader done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			reading(1, "Reviewer successor v1 page 1."),
			reading(2, "Reviewer successor v1 page 2."),
			call(
				"pass",
				json!({"content":"Reviewer finished pages 1 and 2."}),
			),
			say("Reviewer done."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(&s, "both initial readers start", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
			&& item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reader_run = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	show_reference_pages(&s, reader_run.id, &[1], "v1").await;
	drive(&s, "reader commits attempt-1 page 1", || async {
		receipts(&run(&s, reader_run.id).await, "work_return").len() == 1
	})
	.await;
	until_holding(&s).await;

	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(item["status"], "pending", "{item}");
	assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");

	// Successor revision upgrades reviewer AND adds a second IndependentReading page.
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	repaired["load_balancing"][0]["evidence_requirements"] = [1, 2]
		.map(|page| {
			json!({"kind":"independent_reading","source":source,"page":page,
				"participants":["reader","reviewer"]})
		})
		.into_iter()
		.collect();
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-and-add-page-2",
		)
		.await
		.unwrap();
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-with-added-page-2",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(
		&s,
		"both successor reader (for added page 2) and successor reviewer spawn",
		|| async {
			item_seat_runs(&s, "book", "reader")
				.await
				.iter()
				.any(|r| r.id != reader_run.id)
				&& item_seat_runs(&s, "book", "reviewer")
					.await
					.iter()
					.any(|r| r.id != reviewer_run.id)
		},
	)
	.await;
	let succ_reader = item_seat_runs(&s, "book", "reader")
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id)
		.unwrap();
	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	// Finished reader keeps its attempt-1 page-1 receipt and is assigned ONLY the new page 2.
	assert_eq!(
		succ_reader.context.independent_pages,
		vec![(ref_source.clone(), 2)]
	);
	assert_eq!(
		succ_reviewer.context.independent_pages,
		vec![(ref_source.clone(), 1), (ref_source, 2)]
	);

	// Show ONLY page 2 to succ_reader and both pages to succ_reviewer; complete the item.
	show_reference_pages(&s, succ_reader.id, &[2], "v1").await;
	show_reference_pages(&s, succ_reviewer.id, &[1, 2], "v1").await;
	drive(
		&s,
		"book completes with preserved page 1 and new page 2",
		|| async {
			let card = s.card().await;
			item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
		},
	)
	.await;
	assert_eq!(
		receipts(&run(&s, reader_run.id).await, "work_return").len(),
		1,
		"attempt-1 page 1 receipt stays on original reader_run"
	);
	assert_eq!(
		receipts(&run(&s, succ_reader.id).await, "work_return").len(),
		1,
		"successor reader must read only added page 2 without re-reading page 1"
	);
	assert_eq!(
		receipts(&run(&s, succ_reviewer.id).await, "work_return").len(),
		2
	);
	let card = s.card().await;
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

async fn expire_catalog_page_model_route(scenario: &Scenario, version: &str) {
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let f = &scenario.runtime;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut expired_model =
		crate::common::registry_entry(&f.registry, &tenant, "page-model", version).await;
	expired_model.config["media_routes"][0]["expires_at"] =
		json!((chrono::Utc::now() - chrono::Duration::minutes(5)).to_rfc3339());
	let mut tx =
		aidash_server::database::scope::begin_fixture_deployment(f.store.pool.fixture_driver())
			.await
			.unwrap();
	// orm-query-exception: test fixture updates composite-PK registry row metadata directly.
	let expire_sql = Query::update()
		.table(Alias::new("registry"))
		.value(Alias::new("metadata"), json!(expired_model))
		.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
		.and_where(Expr::col(Alias::new("id")).eq("page-model"))
		.and_where(Expr::col(Alias::new("version")).eq(version))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		sqlx::query(&expire_sql)
			.execute(&mut *tx)
			.await
			.unwrap()
			.rows_affected(),
		1
	);
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[case::proceeds_when_preserved_source_authorized(false)]
#[case::fails_closed_when_preserved_source_revoked(true)]
#[tokio::test]
async fn standalone_page_image_followup_after_migration_uses_authorized_preserved_view_and_fails_closed_on_revocation(
	#[case] revoke_preserved: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([["reviewer", "reader"]]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the reviewed page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([
		{"kind":"page_image","source":source,"page":1,"participant":"reader"},
		{"kind":"page_image","source":source,"page":1,"participant":"reviewer"}
	]);
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect page 1 image and confirm totals."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader",
		"book",
		[
			call("pass", json!({"content":"Reader inspected page 1."})),
			say("Reader done."),
			call(
				"work_return",
				json!({"content":"Confirmed invoice total from page 1 is 42."}),
			),
			say("Reader follow-up done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			call(
				"ask",
				json!({
					"thread":"review",
					"to":"reader",
					"content":"Confirm the invoice total you recorded from page 1."
				}),
			),
			call(
				"pass",
				json!({"content":"Reviewer finalized page 1 with confirmed total 42."}),
			),
			say("Reviewer done."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(&s, "reader starts", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
	})
	.await;
	let reader_run = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	show_reference_pages(&s, reader_run.id, &[1], "v1").await;
	drive(&s, "reader passes and reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	drive(&s, "reader completes attempt 1", || async {
		run(&s, reader_run.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;

	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(item["status"], "pending", "{item}");
	assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");

	// Upgrade only reviewer to page-model@2.0.0; reader keeps page-model@1.0.0.
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-standalone-followup",
		)
		.await
		.unwrap();
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-standalone-followup",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(&s, "attempt-2 reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer")
			.await
			.iter()
			.any(|r| r.id != reviewer_run.id)
	})
	.await;
	assert_eq!(item_seat_runs(&s, "book", "reader").await.len(), 1);
	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	show_reference_pages(&s, succ_reviewer.id, &[1], "v1").await;

	// Expire reader's page-model@1.0.0 image route in the catalog before reviewer
	// sends its non-image follow-up ask to reader.
	expire_catalog_page_model_route(&s, "1.0.0").await;

	if revoke_preserved {
		let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
		sqlx::query("SET LOCAL aidash.scope = 'deployment'")
			.execute(&mut *tx)
			.await
			.unwrap();
		sqlx::query(
			"INSERT INTO egress_run_revocations (run_id, tenant, revoked_at, reason) \
			 VALUES ($1, 'acme', now(), 'read_refused')",
		)
		.bind(reader_run.id)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();

		// With reader_run revoked, every outstanding-image gate must treat page 1 as
		// unsatisfied and fail closed into Judgment Hold instead of spawning succ_reader
		// on the expired route or completing the item.
		drive(
			&s,
			"revoked preserved PageImage fails closed into Judgment Hold",
			|| async {
				let card = s.card().await;
				let item = item_record(&card, PAGES_QUEUE, "book");
				item["status"] == "pending" && item["wait_reason"] == "Judgment Hold"
			},
		)
		.await;
		assert_eq!(
			item_seat_runs(&s, "book", "reader").await.len(),
			1,
			"revoked preserved PageImage must not let successor spawn on an expired route"
		);
		let card = s.card().await;
		let item = item_record(&card, PAGES_QUEUE, "book");
		assert_ne!(item["status"], "completed", "{item}");
		assert!(
			!item["history"]
				.as_array()
				.unwrap()
				.iter()
				.any(|ev| ev["operation"] == "deliver"),
			"{item}"
		);
	} else {
		// Preserved reader_run is still authorized, so succ_reader spawns for the
		// non-image follow-up even with an expired image route, without rereading
		// page 1 or triggering another Judgment Hold.
		drive(
			&s,
			"successor reader claims and runs non-image follow-up despite expired route",
			|| async {
				item_seat_runs(&s, "book", "reader")
					.await
					.iter()
					.any(|r| r.id != reader_run.id && r.context.binding_snapshot.is_some())
			},
		)
		.await;
		let succ_reader = item_seat_runs(&s, "book", "reader")
			.await
			.into_iter()
			.find(|r| r.id != reader_run.id)
			.unwrap();
		assert!(
			succ_reader.context.accepted_page_images.is_empty(),
			"successor must not have to re-read page 1"
		);
		assert!(
			succ_reader
				.context
				.binding_snapshot
				.as_ref()
				.is_some_and(|snapshot| !snapshot.model_reads_page_images()),
			"successor binding snapshot must reflect the expired page-model@1.0.0 route"
		);
		// Explicitly run hold_one via work_queue_evaluation_pass while succ_reader has
		// an expired binding snapshot; authorized preserved PageImage must prevent hold.
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
		let card = s.card().await;
		assert_ne!(
			item_record(&card, PAGES_QUEUE, "book")["wait_reason"],
			"Judgment Hold",
			"authorized preserved PageImage must prevent spurious Judgment Hold"
		);

		drive(
			&s,
			"book completes after non-image follow-up without rereading page 1",
			|| async {
				let card = s.card().await;
				item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
			},
		)
		.await;
		assert!(
			run(&s, succ_reader.id)
				.await
				.context
				.accepted_page_images
				.is_empty(),
			"successor reader must complete follow-up without re-reading page 1"
		);
		let card = s.card().await;
		let q = queue_summary(&card, PAGES_QUEUE);
		assert_eq!(q["circuit_broken"], false, "{q}");
		assert_eq!(q["failed"], 0, "{q}");
	}
}

#[rstest::rstest]
#[case::allows_expired_already_satisfied_reader(false)]
#[case::refuses_when_new_page_required_from_expired_reader(true)]
#[tokio::test]
async fn image_recovery_resume_validates_only_outstanding_readers_after_apply(
	#[case] add_new_page: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([{
		"kind":"independent_reading","source":source,"page":1,
		"participants":["reader","reviewer"]
	}]);
	let reading = |page: u32, text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":page}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read page 1."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat("reader", "book", [reading(1, "Reader v1 page 1.")]);
	script.seat(
		"reviewer",
		"book",
		[
			reading(1, "Reviewer successor v1 page 1."),
			call(
				"pass",
				json!({"content":"Reviewer finished page 1 comparison."}),
			),
			say("Reviewer done."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(&s, "both initial readers start", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
			&& item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reader_run = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	show_reference_pages(&s, reader_run.id, &[1], "v1").await;
	drive(&s, "reader commits page 1", || async {
		receipts(&run(&s, reader_run.id).await, "work_return").len() == 1
	})
	.await;
	until_holding(&s).await;

	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	assert_eq!(
		item_record(&card, PAGES_QUEUE, "book")["wait_reason"],
		"Judgment Hold"
	);

	// Apply repaired revision while reader's page-model@1.0.0 route is still valid.
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	if add_new_page {
		repaired["load_balancing"][0]["evidence_requirements"] = [1, 2]
			.map(|page| {
				json!({"kind":"independent_reading","source":source,"page":page,
					"participants":["reader","reviewer"]})
			})
			.into_iter()
			.collect();
	}
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"apply-before-reader-expiry",
		)
		.await
		.unwrap();

	// Now expire reader's page-model@1.0.0 route AFTER topology_apply and BEFORE queue_resume.
	expire_catalog_page_model_route(&s, "1.0.0").await;

	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-after-reader-expiry",
		)
		.await;
	if add_new_page {
		assert!(
			resumed.is_err(),
			"resume must refuse when a newly required page needs an expired reader route: {resumed:?}"
		);
		let card = s.card().await;
		let item = item_record(&card, PAGES_QUEUE, "book");
		assert_eq!(item["status"], "pending", "{item}");
		assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");
		assert_eq!(item_seat_runs(&s, "book", "reader").await.len(), 1);
		assert_eq!(item_seat_runs(&s, "book", "reviewer").await.len(), 1);
	} else {
		let resumed = resumed
			.expect("resume must succeed when already-satisfied reader needs no new page work");
		assert_eq!(resumed["status"], "resumed", "{resumed}");
		drive(&s, "replacement reviewer spawns", || async {
			item_seat_runs(&s, "book", "reviewer")
				.await
				.iter()
				.any(|r| r.id != reviewer_run.id)
		})
		.await;
		assert_eq!(
			item_seat_runs(&s, "book", "reader").await.len(),
			1,
			"already-satisfied reader must not respawn or re-read"
		);
		let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
			.await
			.into_iter()
			.find(|r| r.id != reviewer_run.id)
			.unwrap();
		show_reference_pages(&s, succ_reviewer.id, &[1], "v1").await;
		drive(&s, "book completes with preserved reader proof", || async {
			let card = s.card().await;
			item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
		})
		.await;
		assert_eq!(item_seat_runs(&s, "book", "reader").await.len(), 1);
		let card = s.card().await;
		let q = queue_summary(&card, PAGES_QUEUE);
		assert_eq!(q["circuit_broken"], false, "{q}");
		assert_eq!(q["failed"], 0, "{q}");
	}
}

#[rstest::rstest]
#[tokio::test]
async fn image_recovery_reassigns_seat_with_participant_scoped_non_image_evidence_without_rereading(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the reviewed page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([
		{"kind":"page_image","source":source,"page":1,"participant":"reader"},
		{"kind":"page_image","source":source,"page":1,"participant":"reviewer"},
		{"kind":"file","path":"notes/summary.txt","participant":"reader"}
	]);
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect page 1 and produce summary.txt."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader",
		"book",
		[
			call("pass", json!({"content":"Reader inspected page 1."})),
			say("Reader attempt 1 done."),
			say("Reader successor regenerated non-image evidence."),
		],
	);
	script.seat("reviewer", "book", [say("Reviewer attempt 2 ready.")]);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(&s, "reader starts", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
	})
	.await;
	let reader_run = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	show_reference_pages(&s, reader_run.id, &[1], "v1").await;
	drive(&s, "reader passes and reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	drive(&s, "reader completes attempt 1", || async {
		run(&s, reader_run.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;

	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-with-reader-file-req",
		)
		.await
		.unwrap();
	// Even with reader's image route expired, reader's preserved PageImage stays valid
	// while its participant-scoped File requirement still reassigns reader on attempt 2.
	expire_catalog_page_model_route(&s, "1.0.0").await;
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-with-reader-file-req",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(
		&s,
		"both successor reader (for participant-scoped File requirement) and reviewer spawn",
		|| async {
			item_seat_runs(&s, "book", "reader")
				.await
				.iter()
				.any(|r| r.id != reader_run.id)
				&& item_seat_runs(&s, "book", "reviewer")
					.await
					.iter()
					.any(|r| r.id != reviewer_run.id)
		},
	)
	.await;
	let succ_reader = item_seat_runs(&s, "book", "reader")
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id)
		.unwrap();
	assert!(
		succ_reader.context.independent_pages.is_empty()
			&& succ_reader.context.accepted_page_images.is_empty(),
		"reassigned reader must regenerate non-image evidence without re-reading page 1"
	);
}

async fn insert_shell_operation(
	s: &Scenario,
	run_id: Uuid,
	command: &str,
	exit_code: i64,
	created_at: chrono::DateTime<Utc>,
) {
	let op_id = Uuid::new_v4();
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO core_operations (id, area_id, run_id, credential_id, tenant, principal, request_key, digest, kind, state, epoch, generation, revision, policy_revision, subjects, input, result, created_at, updated_at) \
		 VALUES ($1, $2, $3, $4, 'acme', 'agent', $5, 'fixture', 'shell', 'completed', 1, 1, 1, 1, '[]'::jsonb, $6, $7, $8, $8)",
	)
	.bind(op_id)
	.bind(Uuid::new_v4())
	.bind(run_id)
	.bind(Uuid::new_v4())
	.bind(op_id.to_string())
	.bind(json!({"command": command}))
	.bind(json!({"exit_code": exit_code}))
	.bind(created_at)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

fn three_seat_recovery_topology(extra_reqs: Vec<Value>) -> Value {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut reqs = vec![
		json!({"kind":"page_image","source":source,"page":1,"participant":"reader_a"}),
		json!({"kind":"page_image","source":source,"page":1,"participant":"reader_b"}),
		json!({"kind":"page_image","source":source,"page":1,"participant":"reviewer"}),
	];
	reqs.extend(extra_reqs);
	json!({
		"participants": [
			{"id": "feeder", "agent": "research@1.0.0", "why": "Submits waves of pages"},
			{"id": "reader_a", "agent": "page-reader@1.0.0", "model": "page-model@1.0.0", "why": "Reads page 1 and produces evidence"},
			{"id": "reader_b", "agent": "page-reader@1.0.0", "model": "page-model@1.0.0", "why": "Reads page 1 independently"},
			{"id": "reviewer", "agent": "page-reader@1.0.0", "model": "page-model@1.0.0", "why": "Reviews page 1 and passes to collector"},
			{"id": "collector", "agent": "research@1.0.0", "why": "Collects reviewed pages for Conductor"}
		],
		"threads": [
			{"id": "feed", "participants": ["feeder", "reader_a", "reader_b"], "writers": ["feeder", "reader_a", "reader_b"], "ask": [], "pass": [["feeder", "reader_a"], ["feeder", "reader_b"]], "why": "Feeder hands waves to both readers"},
			{"id": "review", "participants": ["reader_a", "reader_b", "reviewer"], "writers": ["reader_a", "reader_b", "reviewer"], "ask": [], "pass": [["reader_a", "reviewer"], ["reader_b", "reviewer"]], "why": "Readers hand off to reviewer"},
			{"id": "collect", "participants": ["reviewer", "collector"], "writers": ["reviewer", "collector"], "ask": [], "pass": [["reviewer", "collector"]], "why": "Reviewer passes reviewed page to collector"}
		],
		"load_balancing": [{
			"queue": PAGES_QUEUE,
			"members": ["reader_a", "reader_b", "reviewer"],
			"completion_criteria": "Inspect page 1, satisfy evidence requirements, and pass to collector.",
			"evidence_requirements": reqs,
			"why": "Isolate page reading and review across three seats"
		}],
		"entry_points": ["feeder"],
		"exit_points": ["collector"],
		"why_entry_exit": "Feeder submits waves and Collector returns reviewed pages"
	})
}

async fn seed_saved_layer(s: &Scenario, task_id: Uuid, files: BTreeMap<String, Vec<u8>>) {
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		testing::seed_saved_task_layer(outside, &s.runtime.store, "acme", task_id, files).await
	}))
	.await
	.unwrap();
}

async fn seed_read_back(s: &Scenario, run_id: Uuid, rel_path: &str, content: &str) {
	let ctx =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			testing::seed_read_back_event(
				outside,
				&s.runtime.store,
				"acme",
				run_id,
				rel_path,
				content,
			)
			.await
		}))
		.await
		.unwrap();
	update_run_context(s, run_id, &ctx).await;
}

async fn seat_task_count(s: &Scenario, item: &str, seat: &str) -> usize {
	item_seat_runs(s, item, seat)
		.await
		.into_iter()
		.map(|r| r.task_id)
		.collect::<BTreeSet<_>>()
		.len()
}

#[rstest::rstest]
#[case::unscoped_file(false)]
#[case::unscoped_readback(true)]
#[tokio::test]
async fn image_recovery_reassigns_only_verified_unscoped_file_or_readback_producer_and_reaches_judgment(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] is_read_back: bool,
) {
	let extra = if is_read_back {
		vec![json!({"kind":"read_back","path":"notes/summary.txt"})]
	} else {
		vec![json!({"kind":"file","path":"notes/summary.txt"})]
	};
	let team = three_seat_recovery_topology(extra);
	let mut script = Script::team(&["feeder", "reader_a", "reader_b", "reviewer", "collector"]);
	script.queue_members = ["reader_a", "reader_b", "reviewer"]
		.map(String::from)
		.into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect page 1 and save notes/summary.txt."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader_a",
		"book",
		[
			call(
				"pass",
				json!({"content":"Reader A inspected page 1 and wrote summary.txt."}),
			),
			say("Reader A attempt 1 done."),
			say("Reader A successor regenerated summary.txt."),
		],
	);
	script.seat(
		"reader_b",
		"book",
		[
			call("pass", json!({"content":"Reader B inspected page 1."})),
			say("Reader B attempt 1 done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			call(
				"pass",
				json!({"content":"Reviewer verified page 1 and passed to collector."}),
			),
			say("Reviewer attempt 2 done."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;

	drive(&s, "both readers start", || async {
		item_seat_runs(&s, "book", "reader_a").await.len() == 1
			&& item_seat_runs(&s, "book", "reader_b").await.len() == 1
	})
	.await;
	let reader_a_run = item_seat_runs(&s, "book", "reader_a").await.pop().unwrap();
	let reader_b_run = item_seat_runs(&s, "book", "reader_b").await.pop().unwrap();
	show_reference_pages(&s, reader_a_run.id, &[1], "v1").await;
	show_reference_pages(&s, reader_b_run.id, &[1], "v1").await;

	let card = s.card().await;
	let output_dir = item_record(&card, PAGES_QUEUE, "book")["output_dir"]
		.as_str()
		.unwrap()
		.to_owned();
	let prefix = output_dir.trim_start_matches("/work/");
	let required_rel = format!("{prefix}notes/summary.txt");
	let unrelated_rel = format!("{prefix}notes/unrelated.txt");
	let summary_body = "verified summary\n";

	// reader_a genuinely saves the required file (and records read-back when required);
	// reader_b retains only unrelated/empty storage.
	seed_saved_layer(
		&s,
		reader_a_run.task_id,
		BTreeMap::from([(required_rel.clone(), summary_body.as_bytes().to_vec())]),
	)
	.await;
	if is_read_back {
		seed_read_back(&s, reader_a_run.id, &required_rel, summary_body).await;
	}
	seed_saved_layer(
		&s,
		reader_b_run.task_id,
		if is_read_back {
			BTreeMap::new()
		} else {
			BTreeMap::from([(unrelated_rel, b"unrelated\n".to_vec())])
		},
	)
	.await;

	drive(&s, "reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	drive(&s, "both readers complete attempt 1", || async {
		run(&s, reader_a_run.id).await.phase().is_terminal()
			&& run(&s, reader_b_run.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;

	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][3]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-verified-file-producer",
		)
		.await
		.unwrap();
	expire_catalog_page_model_route(&s, "1.0.0").await;
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-verified-file-producer",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(
		&s,
		"successor reviewer and verified producer reader_a spawn",
		|| async {
			item_seat_runs(&s, "book", "reviewer")
				.await
				.iter()
				.any(|r| r.id != reviewer_run.id)
				&& item_seat_runs(&s, "book", "reader_a")
					.await
					.iter()
					.any(|r| r.id != reader_a_run.id)
		},
	)
	.await;
	assert_eq!(
		item_seat_runs(&s, "book", "reader_b").await.len(),
		1,
		"unrelated reader_b with empty/unrelated storage must not spawn a new Run"
	);
	assert_eq!(
		seat_task_count(&s, "book", "reader_b").await,
		1,
		"unrelated reader_b with empty/unrelated storage must not spawn a new Task"
	);
	let succ_reader_a = item_seat_runs(&s, "book", "reader_a")
		.await
		.into_iter()
		.find(|r| r.id != reader_a_run.id)
		.unwrap();
	assert!(
		succ_reader_a.context.independent_pages.is_empty()
			&& succ_reader_a.context.accepted_page_images.is_empty(),
		"reassigned reader_a must not re-read page 1"
	);
	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	show_reference_pages(&s, succ_reviewer.id, &[1], "v1").await;
	seed_saved_layer(
		&s,
		succ_reader_a.task_id,
		BTreeMap::from([(required_rel.clone(), summary_body.as_bytes().to_vec())]),
	)
	.await;
	if is_read_back {
		seed_read_back(&s, succ_reader_a.id, &required_rel, summary_body).await;
	}

	drive(&s, "book reaches judgment and completes", || async {
		let card = s.card().await;
		item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
	})
	.await;
	assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
	assert_eq!(seat_task_count(&s, "book", "reader_b").await, 1);
	let card = s.card().await;
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

#[rstest::rstest]
#[case::newest_pass_reassigns_producer(true)]
#[case::stale_pass_overridden_by_newer_failure(false)]
#[tokio::test]
async fn image_recovery_uses_judge_command_selection_for_unscoped_command_and_reaches_judgment(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] reader_a_is_newest_pass: bool,
) {
	let team = three_seat_recovery_topology(vec![
		json!({"kind":"command","command":"cargo test --quiet"}),
	]);
	let mut script = Script::team(&["feeder", "reader_a", "reader_b", "reviewer", "collector"]);
	script.queue_members = ["reader_a", "reader_b", "reviewer"]
		.map(String::from)
		.into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect page 1 and run cargo test --quiet."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader_a",
		"book",
		[
			call("pass", json!({"content":"Reader A inspected page 1."})),
			say("Reader A attempt 1 done."),
			say("Reader A successor re-ran command."),
		],
	);
	script.seat(
		"reader_b",
		"book",
		[
			call("pass", json!({"content":"Reader B inspected page 1."})),
			say("Reader B attempt 1 done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			call(
				"pass",
				json!({"content":"Reviewer verified page 1 and passed to collector."}),
			),
			say("Reviewer attempt 2 done."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;

	drive(&s, "both readers start", || async {
		item_seat_runs(&s, "book", "reader_a").await.len() == 1
			&& item_seat_runs(&s, "book", "reader_b").await.len() == 1
	})
	.await;
	let reader_a_run = item_seat_runs(&s, "book", "reader_a").await.pop().unwrap();
	let reader_b_run = item_seat_runs(&s, "book", "reader_b").await.pop().unwrap();
	show_reference_pages(&s, reader_a_run.id, &[1], "v1").await;
	show_reference_pages(&s, reader_b_run.id, &[1], "v1").await;

	let earlier = Utc::now() - chrono::Duration::seconds(10);
	let later = Utc::now() - chrono::Duration::seconds(2);
	if reader_a_is_newest_pass {
		insert_shell_operation(&s, reader_b_run.id, "cargo test --quiet", 1, earlier).await;
		insert_shell_operation(&s, reader_a_run.id, "cargo test --quiet", 0, later).await;
	} else {
		insert_shell_operation(&s, reader_a_run.id, "cargo test --quiet", 0, earlier).await;
		insert_shell_operation(&s, reader_b_run.id, "cargo test --quiet", 1, later).await;
	}

	drive(&s, "reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	drive(&s, "both readers complete attempt 1", || async {
		run(&s, reader_a_run.id).await.phase().is_terminal()
			&& run(&s, reader_b_run.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;

	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][3]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-unscoped-command-selection",
		)
		.await
		.unwrap();
	expire_catalog_page_model_route(&s, "1.0.0").await;
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-unscoped-command-selection",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(&s, "successor reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer")
			.await
			.iter()
			.any(|r| r.id != reviewer_run.id)
	})
	.await;
	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	show_reference_pages(&s, succ_reviewer.id, &[1], "v1").await;

	if reader_a_is_newest_pass {
		drive(&s, "successor reader_a spawns", || async {
			item_seat_runs(&s, "book", "reader_a")
				.await
				.iter()
				.any(|r| r.id != reader_a_run.id)
		})
		.await;
		let succ_reader_a = item_seat_runs(&s, "book", "reader_a")
			.await
			.into_iter()
			.find(|r| r.id != reader_a_run.id)
			.unwrap();
		assert!(
			succ_reader_a.context.independent_pages.is_empty()
				&& succ_reader_a.context.accepted_page_images.is_empty(),
			"reassigned reader_a must not re-read page 1"
		);
		assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
		assert_eq!(seat_task_count(&s, "book", "reader_b").await, 1);
		insert_shell_operation(&s, succ_reader_a.id, "cargo test --quiet", 0, Utc::now()).await;
	} else {
		assert_eq!(
			item_seat_runs(&s, "book", "reader_a").await.len(),
			1,
			"reader_a with stale pass overridden by newer failure in reader_b must not respawn"
		);
		assert_eq!(seat_task_count(&s, "book", "reader_a").await, 1);
		assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
		assert_eq!(seat_task_count(&s, "book", "reader_b").await, 1);
		insert_shell_operation(&s, succ_reviewer.id, "cargo test --quiet", 0, Utc::now()).await;
	}

	drive(&s, "book reaches judgment and completes", || async {
		let card = s.card().await;
		item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
	})
	.await;
	assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
	assert_eq!(seat_task_count(&s, "book", "reader_b").await, 1);
	if !reader_a_is_newest_pass {
		assert_eq!(item_seat_runs(&s, "book", "reader_a").await.len(), 1);
		assert_eq!(seat_task_count(&s, "book", "reader_a").await, 1);
	}
	let card = s.card().await;
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

async fn insert_broken_storage_layer(s: &Scenario, task_id: Uuid, withdrawn: bool) {
	let task = s.runtime.store.task(&TEST_FIXTURE, task_id).await.unwrap();
	let space = s
		.runtime
		.store
		.thread(&TEST_FIXTURE, task.thread_id)
		.await
		.unwrap()
		.scratch_space_id;
	let base_id = Uuid::new_v4();
	let layer_id = Uuid::new_v4();
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO execution_space_base_versions (id, tenant, scratch_space_id, digest, manifest_bytes, is_current, created_at) \
		 VALUES ($1, 'acme', $2, $3, 128, false, now())",
	)
	.bind(base_id)
	.bind(space)
	.bind(format!("sha256:{}", "00".repeat(32)))
	.execute(&mut *tx)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO execution_task_layers (id, tenant, scratch_space_id, task_id, task_generation, base_version_id, result_version_id, storage_bytes, last_active_at, state, outcome, has_volume, discarded) \
		 VALUES ($1, 'acme', $2, $3, 1, $4, $4, 1024, now(), $5, 'saved', false, $6)",
	)
	.bind(layer_id)
	.bind(space)
	.bind(task_id)
	.bind(base_id)
	.bind(if withdrawn { "unsaved" } else { "released" })
	.bind(withdrawn)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn revoke_run_in_db(s: &Scenario, run_id: Uuid) {
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO egress_run_revocations (run_id, tenant, revoked_at, reason) \
		 VALUES ($1, 'acme', now(), 'fixture revocation')",
	)
	.bind(run_id)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn clear_run_revocation_in_db(s: &Scenario, run_id: Uuid) {
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query("DELETE FROM egress_run_revocations WHERE run_id = $1 AND tenant = 'acme'")
		.bind(run_id)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn queue_resume_receipt_replay_returns_committed_receipt_without_reading_other_held_item_storage(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes reviewed page to collector"});
	team["load_balancing"][0]["concurrency"] = json!(2);
	team["load_balancing"][0]["evidence_requirements"] = json!([
		{"kind":"page_image","source":source,"page":1,"participant":"reader"},
		{"kind":"page_image","source":source,"page":1,"participant":"reviewer"},
		{"kind":"file","path":"notes/summary.txt"}
	]);

	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book-a","instruction":"Process book A."},
					{"item_id":"book-b","instruction":"Process book B."}
				]}),
			),
			say("Queued book-a and book-b."),
		],
	);
	for item in ["book-a", "book-b"] {
		script.seat(
			"reader",
			item,
			[
				call(
					"pass",
					json!({"content": format!("Reader finished {item}.")}),
				),
				say("Reader attempt 1 done."),
				say("Reader successor done."),
			],
		);
		script.seat(
			"reviewer",
			item,
			[
				call(
					"pass",
					json!({"content": format!("Reviewer finished {item}.")}),
				),
				say("Reviewer done."),
			],
		);
	}
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;

	drive(&s, "book-a and book-b readers start", || async {
		item_seat_runs(&s, "book-a", "reader").await.len() == 1
			&& item_seat_runs(&s, "book-b", "reader").await.len() == 1
	})
	.await;
	let reader_a = item_seat_runs(&s, "book-a", "reader").await.pop().unwrap();
	let reader_b = item_seat_runs(&s, "book-b", "reader").await.pop().unwrap();
	show_reference_pages(&s, reader_a.id, &[1], "v1").await;
	show_reference_pages(&s, reader_b.id, &[1], "v1").await;

	drive(&s, "book-a reviewer spawns", || async {
		item_seat_runs(&s, "book-a", "reviewer").await.len() == 1
	})
	.await;
	let reviewer_a = item_seat_runs(&s, "book-a", "reviewer")
		.await
		.pop()
		.unwrap();
	pause_run_on_media_route(&s, reviewer_a.id).await;
	drive(&s, "book-a reader finishes attempt 1", || async {
		run(&s, reader_a.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book-a")["wait_reason"],
		"Judgment Hold"
	);

	// Repair revision and commit queue_resume for book-a under key "resume-a".
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-for-book-a",
		)
		.await
		.unwrap();
	let committed_a = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-a",
		)
		.await
		.unwrap();
	assert_eq!(committed_a["status"], "resumed", "{committed_a}");
	assert_eq!(committed_a["item"], "book-a", "{committed_a}");

	// Now book-b becomes held with broken (missing manifest blob) storage on its finished reader.
	drive(&s, "book-b reviewer spawns", || async {
		item_seat_runs(&s, "book-b", "reviewer").await.len() == 1
	})
	.await;
	let reviewer_b = item_seat_runs(&s, "book-b", "reviewer")
		.await
		.pop()
		.unwrap();
	pause_run_on_media_route(&s, reviewer_b.id).await;
	insert_broken_storage_layer(&s, reader_b.task_id, false).await;
	drive(&s, "book-b reader completes attempt 1", || async {
		run(&s, reader_b.id).await.phase().is_terminal()
	})
	.await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book-b")["wait_reason"],
		"Judgment Hold"
	);

	// Exact-key replay of "resume-a" MUST return book-a's committed receipt with
	// zero storage reads or errors from book-b (ADR 0258).
	let replayed_a = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-a",
		)
		.await
		.expect("exact-key replay must return book-a receipt without failing on book-b storage");
	assert_eq!(replayed_a, committed_a);
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book-b")["attempts"],
		1,
		"replaying book-a must leave book-b undisturbed"
	);

	// Negative control: a fresh key targeting book-b DOES hit book-b's broken
	// storage and fails without creating a new attempt for book-b.
	let fresh_b = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-b-fresh",
		)
		.await;
	assert!(
		fresh_b.is_err(),
		"fresh resume targeting book-b must fail on broken manifest storage: {fresh_b:?}"
	);
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book-b")["attempts"],
		1
	);
}

#[derive(Clone, Copy)]
enum FailClosedRecoveryCase {
	RevokedCommandSource,
	UnavailableSiblingStorage,
	RevokedFileSourceResolvedOnRetry,
}

#[rstest::rstest]
#[case::revoked_command_source(FailClosedRecoveryCase::RevokedCommandSource)]
#[case::unavailable_sibling_storage(FailClosedRecoveryCase::UnavailableSiblingStorage)]
#[case::revoked_file_source_resolved_on_retry(
	FailClosedRecoveryCase::RevokedFileSourceResolvedOnRetry
)]
#[tokio::test]
async fn image_recovery_refuses_when_unscoped_evidence_source_is_revoked_or_unavailable(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] case: FailClosedRecoveryCase,
) {
	let extra = match case {
		FailClosedRecoveryCase::RevokedCommandSource => {
			vec![json!({"kind":"command","command":"cargo test --quiet"})]
		}
		FailClosedRecoveryCase::UnavailableSiblingStorage
		| FailClosedRecoveryCase::RevokedFileSourceResolvedOnRetry => {
			vec![json!({"kind":"file","path":"notes/summary.txt"})]
		}
	};
	let team = three_seat_recovery_topology(extra);
	let mut script = Script::team(&["feeder", "reader_a", "reader_b", "reviewer", "collector"]);
	script.queue_members = ["reader_a", "reader_b", "reviewer"]
		.map(String::from)
		.into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect page 1 and produce unscoped evidence."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader_a",
		"book",
		[
			call("pass", json!({"content":"Reader A done."})),
			say("Reader A attempt 1 done."),
			say("Reader A successor done."),
		],
	);
	script.seat(
		"reader_b",
		"book",
		[
			call("pass", json!({"content":"Reader B done."})),
			say("Reader B attempt 1 done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			call("pass", json!({"content":"Reviewer passed to collector."})),
			say("Reviewer attempt 2 done."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;

	drive(&s, "both readers start", || async {
		item_seat_runs(&s, "book", "reader_a").await.len() == 1
			&& item_seat_runs(&s, "book", "reader_b").await.len() == 1
	})
	.await;
	let reader_a_run = item_seat_runs(&s, "book", "reader_a").await.pop().unwrap();
	let reader_b_run = item_seat_runs(&s, "book", "reader_b").await.pop().unwrap();
	show_reference_pages(&s, reader_a_run.id, &[1], "v1").await;
	show_reference_pages(&s, reader_b_run.id, &[1], "v1").await;

	let output_dir = item_record(&s.card().await, PAGES_QUEUE, "book")["output_dir"]
		.as_str()
		.unwrap()
		.to_owned();
	let required_rel = format!(
		"{}notes/summary.txt",
		output_dir.trim_start_matches("/work/")
	);
	let summary_body = "verified summary\n";

	match case {
		FailClosedRecoveryCase::RevokedCommandSource => {
			let earlier = Utc::now() - chrono::Duration::seconds(10);
			let later = Utc::now() - chrono::Duration::seconds(2);
			insert_shell_operation(&s, reader_a_run.id, "cargo test --quiet", 0, earlier).await;
			insert_shell_operation(&s, reader_b_run.id, "cargo test --quiet", 1, later).await;
		}
		FailClosedRecoveryCase::UnavailableSiblingStorage => {
			seed_saved_layer(
				&s,
				reader_a_run.task_id,
				BTreeMap::from([(required_rel.clone(), summary_body.as_bytes().to_vec())]),
			)
			.await;
			insert_broken_storage_layer(&s, reader_b_run.task_id, true).await;
		}
		FailClosedRecoveryCase::RevokedFileSourceResolvedOnRetry => {
			seed_saved_layer(
				&s,
				reader_a_run.task_id,
				BTreeMap::from([(required_rel.clone(), summary_body.as_bytes().to_vec())]),
			)
			.await;
			seed_saved_layer(&s, reader_b_run.task_id, BTreeMap::new()).await;
		}
	}

	drive(&s, "reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	drive(&s, "both readers finish attempt 1", || async {
		run(&s, reader_a_run.id).await.phase().is_terminal()
			&& run(&s, reader_b_run.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}

	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][3]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-fail-closed-evidence",
		)
		.await
		.unwrap();

	if matches!(
		case,
		FailClosedRecoveryCase::RevokedCommandSource
			| FailClosedRecoveryCase::RevokedFileSourceResolvedOnRetry
	) {
		revoke_run_in_db(&s, reader_b_run.id).await;
	}

	let blocked = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-while-unverifiable",
		)
		.await;
	assert!(
		blocked.is_err(),
		"recovery must fail closed when a participant source is revoked or unavailable: {blocked:?}"
	);
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(item["status"], "pending", "{item}");
	assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");
	assert_eq!(
		item["attempts"], 1,
		"refused recovery must spend zero attempts"
	);
	assert_eq!(item_seat_runs(&s, "book", "reader_a").await.len(), 1);
	assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
	assert_eq!(item_seat_runs(&s, "book", "reviewer").await.len(), 1);

	if matches!(
		case,
		FailClosedRecoveryCase::RevokedFileSourceResolvedOnRetry
	) {
		clear_run_revocation_in_db(&s, reader_b_run.id).await;
		let resumed = authority
			.team_call(
				&s.runtime,
				&root,
				"queue_resume",
				json!({"queue":PAGES_QUEUE}),
				"resume-after-revocation-resolved",
			)
			.await
			.expect("recovery must succeed once the source revocation is resolved");
		assert_eq!(resumed["status"], "resumed", "{resumed}");
		drive(&s, "successor reader_a and reviewer spawn", || async {
			item_seat_runs(&s, "book", "reader_a").await.len() == 2
				&& item_seat_runs(&s, "book", "reviewer").await.len() == 2
		})
		.await;
		assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn image_recovery_skips_finished_readback_holder_when_carried_seat_holds_verified_file(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team =
		three_seat_recovery_topology(vec![json!({"kind":"read_back","path":"notes/summary.txt"})]);
	let mut script = Script::team(&["feeder", "reader_a", "reader_b", "reviewer", "collector"]);
	script.queue_members = ["reader_a", "reader_b", "reviewer"]
		.map(String::from)
		.into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect page 1 and save notes/summary.txt."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader_a",
		"book",
		[
			call("pass", json!({"content":"Reader A done."})),
			say("Reader A attempt 1 done."),
		],
	);
	script.seat(
		"reader_b",
		"book",
		[
			call("pass", json!({"content":"Reader B done."})),
			say("Reader B attempt 1 done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			call(
				"pass",
				json!({"content":"Reviewer passed verified file to collector."}),
			),
			say("Reviewer attempt 2 done."),
		],
	);
	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;

	drive(&s, "both readers start", || async {
		item_seat_runs(&s, "book", "reader_a").await.len() == 1
			&& item_seat_runs(&s, "book", "reader_b").await.len() == 1
	})
	.await;
	let reader_a_run = item_seat_runs(&s, "book", "reader_a").await.pop().unwrap();
	let reader_b_run = item_seat_runs(&s, "book", "reader_b").await.pop().unwrap();
	show_reference_pages(&s, reader_a_run.id, &[1], "v1").await;
	show_reference_pages(&s, reader_b_run.id, &[1], "v1").await;

	let output_dir = item_record(&s.card().await, PAGES_QUEUE, "book")["output_dir"]
		.as_str()
		.unwrap()
		.to_owned();
	let required_rel = format!(
		"{}notes/summary.txt",
		output_dir.trim_start_matches("/work/")
	);
	let summary_body = "verified summary\n";

	// Finished reader_a holds the verified file WITH a self-readback receipt.
	seed_saved_layer(
		&s,
		reader_a_run.task_id,
		BTreeMap::from([(required_rel.clone(), summary_body.as_bytes().to_vec())]),
	)
	.await;
	seed_read_back(&s, reader_a_run.id, &required_rel, summary_body).await;
	seed_saved_layer(&s, reader_b_run.task_id, BTreeMap::new()).await;

	drive(&s, "reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	// Carried seat reviewer ALSO holds the identical verified file (without self-readback).
	seed_saved_layer(
		&s,
		reviewer_run.task_id,
		BTreeMap::from([(required_rel.clone(), summary_body.as_bytes().to_vec())]),
	)
	.await;
	drive(&s, "both readers complete attempt 1", || async {
		run(&s, reader_a_run.id).await.phase().is_terminal()
			&& run(&s, reader_b_run.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}

	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][3]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-carried-verified-file",
		)
		.await
		.unwrap();
	expire_catalog_page_model_route(&s, "1.0.0").await;
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-carried-verified-file",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	drive(&s, "successor reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer")
			.await
			.iter()
			.any(|r| r.id != reviewer_run.id)
	})
	.await;
	assert_eq!(
		item_seat_runs(&s, "book", "reader_a").await.len(),
		1,
		"finished reader_a must not respawn when carried reviewer already holds the verified file"
	);
	assert_eq!(seat_task_count(&s, "book", "reader_a").await, 1);
	assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
	assert_eq!(seat_task_count(&s, "book", "reader_b").await, 1);

	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	show_reference_pages(&s, succ_reviewer.id, &[1], "v1").await;
	seed_saved_layer(
		&s,
		succ_reviewer.task_id,
		BTreeMap::from([(required_rel, summary_body.as_bytes().to_vec())]),
	)
	.await;
	drive(&s, "book reaches judgment and completes", || async {
		let card = s.card().await;
		item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
	})
	.await;
	assert_eq!(item_seat_runs(&s, "book", "reader_a").await.len(), 1);
	assert_eq!(seat_task_count(&s, "book", "reader_a").await, 1);
	assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
	assert_eq!(seat_task_count(&s, "book", "reader_b").await, 1);
}

async fn insert_pending_stowed_checkpoint(s: &Scenario, task_id: Uuid) -> (Uuid, Uuid) {
	let task = s.runtime.store.task(&TEST_FIXTURE, task_id).await.unwrap();
	let space = s
		.runtime
		.store
		.thread(&TEST_FIXTURE, task.thread_id)
		.await
		.unwrap()
		.scratch_space_id;
	let base_id = Uuid::new_v4();
	let layer_id = Uuid::new_v4();
	let checkpoint_id = Uuid::new_v4();
	let digest = format!("sha256:{}", "11".repeat(32));
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO execution_space_base_versions (id, tenant, scratch_space_id, digest, manifest_bytes, is_current, created_at) \
		 VALUES ($1, 'acme', $2, $3, 128, false, now())",
	)
	.bind(base_id)
	.bind(space)
	.bind(&digest)
	.execute(&mut *tx)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO execution_task_layers (id, tenant, scratch_space_id, task_id, task_generation, base_version_id, result_version_id, storage_bytes, last_active_at, state, outcome, has_volume, discarded, restore) \
		 VALUES ($1, 'acme', $2, $3, 1, $4, NULL, 1024, now(), 'stowed', NULL, false, false, $5)",
	)
	.bind(layer_id)
	.bind(space)
	.bind(task_id)
	.bind(base_id)
	.bind(&digest)
	.execute(&mut *tx)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO execution_layer_checkpoints (id, tenant, scratch_space_id, layer_id, task_generation, ended_at, state, digest, kind, final_generation, position, requested, attempts, materialization_state, materialization_attempts) \
		 VALUES ($1, 'acme', $2, $3, 1, now(), 'saved', $4, 'final', 1, 1, false, 0, 'not_requested', 0)",
	)
	.bind(checkpoint_id)
	.bind(space)
	.bind(layer_id)
	.bind(&digest)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	(layer_id, checkpoint_id)
}

async fn checkpoint_materialization_status(
	s: &Scenario,
	checkpoint_id: Uuid,
) -> (String, Option<chrono::DateTime<Utc>>) {
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	let row: (String, Option<chrono::DateTime<Utc>>) = sqlx::query_as(
		"SELECT materialization_state, materialization_requested_at \
		 FROM execution_layer_checkpoints WHERE id = $1 AND tenant = 'acme'",
	)
	.bind(checkpoint_id)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	row
}

async fn delete_task_layer(s: &Scenario, layer_id: Uuid) {
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"DELETE FROM execution_task_layer_commands WHERE layer_id = $1 AND tenant = 'acme'",
	)
	.bind(layer_id)
	.execute(&mut *tx)
	.await
	.unwrap();
	sqlx::query("DELETE FROM execution_layer_checkpoints WHERE layer_id = $1 AND tenant = 'acme'")
		.bind(layer_id)
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query("DELETE FROM execution_task_layers WHERE id = $1 AND tenant = 'acme'")
		.bind(layer_id)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

async fn card_at(s: &Scenario, thread_id: Uuid) -> Value {
	let (status, body) = common::get(
		&s.app,
		&s.token,
		&format!("/api/threads/{thread_id}/topology"),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	body
}

#[rstest::rstest]
#[tokio::test]
async fn image_recovery_queue_resume_prefetches_live_task_plan_team_sharing_queue_name_with_finished_team_and_reaches_judgment(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let old_team = json!({
		"participants":[
			{"id":"old_feeder","agent":"research@1.0.0","why":"Submit earlier batch items"},
			{"id":"old_worker","agent":"research@1.0.0","why":"Process earlier batch item"},
			{"id":"old_collector","agent":"research@1.0.0","why":"Collect earlier batch output"}
		],
		"threads":[
			{"id":"old_feed","participants":["old_feeder","old_worker"],"writers":["old_feeder"],
				"ask":[],"pass":[["old_feeder","old_worker"]],"why":"Feed earlier batch"},
			{"id":"old_collect","participants":["old_worker","old_collector"],
				"writers":["old_worker","old_collector"],"ask":[],"pass":[["old_worker","old_collector"]],
				"why":"Collect earlier batch"}
		],
		"load_balancing":[{
			"queue":PAGES_QUEUE,
			"members":["old_worker"],
			"completion_criteria":"Earlier batch item processed.",
			"why":"Earlier finished Task Plan team using the same queue name"
		}],
		"entry_points":["old_feeder"],
		"exit_points":["old_collector"],
		"why_entry_exit":"Run earlier batch on pages queue"
	});
	let live_team =
		three_seat_recovery_topology(vec![json!({"kind":"file","path":"notes/summary.txt"})]);

	let mut script = Script::team(&[
		"old_feeder",
		"old_worker",
		"old_collector",
		"feeder",
		"reader_a",
		"reader_b",
		"reviewer",
		"collector",
	]);
	script.queue_members = ["old_worker", "reader_a", "reader_b", "reviewer"]
		.map(String::from)
		.into();
	script.conductor = plan_opening(&plan(0, [plan_task("old_batch", old_team)]));
	script.brain = Some(holding());
	script.member(
		"old_feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"old","final":true,"items":[
					{"item_id":"old-book","instruction":"Finish earlier batch item."}
				]}),
			),
			say("Queued old-book."),
		],
	);
	script.seat(
		"old_worker",
		"old-book",
		[
			call("pass", json!({"content":"Old batch completed old-book."})),
			say("Old worker done."),
		],
	);
	script.member("old_collector", [say("Old collector done.")]);
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"live","final":true,"items":[
					{"item_id":"live-book","instruction":"Inspect page 1 and save notes/summary.txt."}
				]}),
			),
			say("Queued live-book."),
		],
	);
	script.seat(
		"reader_a",
		"live-book",
		[
			call(
				"pass",
				json!({"content":"Reader A inspected page 1 and wrote summary.txt."}),
			),
			say("Reader A attempt 1 done."),
			say("Reader A successor regenerated summary.txt."),
		],
	);
	script.seat(
		"reader_b",
		"live-book",
		[
			call("pass", json!({"content":"Reader B inspected page 1."})),
			say("Reader B attempt 1 done."),
		],
	);
	script.seat(
		"reviewer",
		"live-book",
		[
			call(
				"pass",
				json!({"content":"Reviewer verified page 1 and passed to collector."}),
			),
			say("Reviewer attempt 2 done."),
		],
	);
	script.member("collector", [say("Collector done.")]);

	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;

	drive(&s, "old_batch Task Plan team finishes", || async {
		let card = s.card().await;
		card["task_plan"]["plan"]["entries"]["old_batch"]["execution"] == "finished"
	})
	.await;
	until_holding(&s).await;

	let (auth, root) = authority(&s).await;
	let appended = auth
		.task_plan_call(
			&s.runtime,
			&root,
			"task_plan_apply",
			json!({"document": json!({
				"revision": 1,
				"operations": [{"operation": "append", "task": plan_task("live_batch", live_team.clone())}]
			}).to_string()}),
			"append-live-batch",
		)
		.await
		.unwrap();
	assert_eq!(appended["violations"], json!([]), "{appended}");

	let root_card = s.card().await;
	let old_card_id: Uuid =
		serde_json::from_value(root_card["task_plan"]["cards"]["old_batch"].clone()).unwrap();
	let live_card_id: Uuid =
		serde_json::from_value(root_card["task_plan"]["cards"]["live_batch"].clone()).unwrap();
	assert_ne!(old_card_id, live_card_id);
	assert_eq!(
		root_card["task_plan"]["plan"]["entries"]["old_batch"]["execution"],
		"finished"
	);

	drive(&s, "live-book readers start", || async {
		item_seat_runs(&s, "live-book", "reader_a").await.len() == 1
			&& item_seat_runs(&s, "live-book", "reader_b").await.len() == 1
	})
	.await;
	let reader_a_run = item_seat_runs(&s, "live-book", "reader_a")
		.await
		.pop()
		.unwrap();
	let reader_b_run = item_seat_runs(&s, "live-book", "reader_b")
		.await
		.pop()
		.unwrap();
	show_reference_pages(&s, reader_a_run.id, &[1], "v1").await;
	show_reference_pages(&s, reader_b_run.id, &[1], "v1").await;

	let live_card = card_at(&s, live_card_id).await;
	let output_dir = item_record(&live_card, PAGES_QUEUE, "live-book")["output_dir"]
		.as_str()
		.unwrap()
		.to_owned();
	let required_rel = format!(
		"{}notes/summary.txt",
		output_dir.trim_start_matches("/work/")
	);
	let summary_body = "verified live-batch summary\n";
	seed_saved_layer(
		&s,
		reader_a_run.task_id,
		BTreeMap::from([(required_rel.clone(), summary_body.as_bytes().to_vec())]),
	)
	.await;
	seed_saved_layer(&s, reader_b_run.task_id, BTreeMap::new()).await;

	drive(&s, "live-book reviewer spawns", || async {
		item_seat_runs(&s, "live-book", "reviewer").await.len() == 1
	})
	.await;
	let reviewer_run = item_seat_runs(&s, "live-book", "reviewer")
		.await
		.pop()
		.unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	drive(&s, "live-book readers finish attempt 1", || async {
		run(&s, reader_a_run.id).await.phase().is_terminal()
			&& run(&s, reader_b_run.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	assert_eq!(
		item_record(&card_at(&s, live_card_id).await, PAGES_QUEUE, "live-book")["wait_reason"],
		"Judgment Hold"
	);

	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = live_team.clone();
	repaired["participants"][3]["model"] = json!("page-model@2.0.0");
	repaired["participants"][3]["why"] =
		json!("Reviewer upgraded to image-capable page-model@2.0.0.");
	let (auth, root) = authority(&s).await;
	let edited = auth
		.task_plan_call(
			&s.runtime,
			&root,
			"task_plan_apply",
			json!({"document": json!({
				"revision": 2,
				"operations": [{"operation": "edit", "task": plan_task("live_batch", repaired)}]
			}).to_string()}),
			"edit-live-batch-repair",
		)
		.await
		.unwrap();
	assert_eq!(edited["violations"], json!([]), "{edited}");
	expire_catalog_page_model_route(&s, "1.0.0").await;

	// Both old_batch (finished) and live_batch (live held) share PAGES_QUEUE.
	// Prefetch must reuse queue_team's live-team selector so saved unscoped File
	// evidence is fetched for live_batch and queue_resume succeeds without Stale.
	let resumed = auth
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-live-batch-same-queue-name",
		)
		.await
		.expect(
			"queue_resume must prefetch live Task Plan team even when finished team shares queue name",
		);
	assert_eq!(resumed["status"], "resumed", "{resumed}");
	assert_eq!(resumed["item"], "live-book", "{resumed}");

	drive(
		&s,
		"successor reviewer and verified producer reader_a spawn",
		|| async {
			item_seat_runs(&s, "live-book", "reviewer")
				.await
				.iter()
				.any(|r| r.id != reviewer_run.id)
				&& item_seat_runs(&s, "live-book", "reader_a")
					.await
					.iter()
					.any(|r| r.id != reader_a_run.id)
		},
	)
	.await;
	assert_eq!(item_seat_runs(&s, "live-book", "reader_b").await.len(), 1);
	assert_eq!(seat_task_count(&s, "live-book", "reader_b").await, 1);

	let succ_reader_a = item_seat_runs(&s, "live-book", "reader_a")
		.await
		.into_iter()
		.find(|r| r.id != reader_a_run.id)
		.unwrap();
	let succ_reviewer = item_seat_runs(&s, "live-book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	show_reference_pages(&s, succ_reviewer.id, &[1], "v1").await;
	seed_saved_layer(
		&s,
		succ_reader_a.task_id,
		BTreeMap::from([(required_rel, summary_body.as_bytes().to_vec())]),
	)
	.await;

	drive(&s, "live-book reaches judgment and completes", || async {
		let card = card_at(&s, live_card_id).await;
		item_record(&card, PAGES_QUEUE, "live-book")["status"] == "completed"
	})
	.await;
	assert_eq!(item_seat_runs(&s, "live-book", "reader_b").await.len(), 1);
	let live_card = card_at(&s, live_card_id).await;
	let q = queue_summary(&live_card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

#[rstest::rstest]
#[tokio::test]
async fn image_recovery_rejects_ineligible_resume_and_resolution_before_storage_prefetch_then_explicit_migrate_item_succeeds(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team =
		three_seat_recovery_topology(vec![json!({"kind":"file","path":"notes/summary.txt"})]);
	let mut script = Script::team(&["feeder", "reader_a", "reader_b", "reviewer", "collector"]);
	script.queue_members = ["reader_a", "reader_b", "reviewer"]
		.map(String::from)
		.into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect page 1 and save notes/summary.txt."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader_a",
		"book",
		[
			call(
				"pass",
				json!({"content":"Reader A inspected page 1 and wrote summary.txt."}),
			),
			say("Reader A attempt 1 done."),
			say("Reader A successor regenerated summary.txt."),
		],
	);
	script.seat(
		"reader_b",
		"book",
		[
			call("pass", json!({"content":"Reader B inspected page 1."})),
			say("Reader B attempt 1 done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			call(
				"topology_request",
				json!({"reason":"Reviewer needs an image-capable model for page 1."}),
			),
			call(
				"pass",
				json!({"content":"Reviewer verified page 1 and passed to collector."}),
			),
			say("Reviewer attempt 2 done."),
		],
	);
	script.member("collector", [say("Collector done.")]);

	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;

	drive(&s, "both readers start", || async {
		item_seat_runs(&s, "book", "reader_a").await.len() == 1
			&& item_seat_runs(&s, "book", "reader_b").await.len() == 1
	})
	.await;
	let reader_a_run = item_seat_runs(&s, "book", "reader_a").await.pop().unwrap();
	let reader_b_run = item_seat_runs(&s, "book", "reader_b").await.pop().unwrap();
	show_reference_pages(&s, reader_a_run.id, &[1], "v1").await;
	show_reference_pages(&s, reader_b_run.id, &[1], "v1").await;

	drive(
		&s,
		"reviewer opens explicit TopologyRequest and parks",
		|| async {
			stored(&s).await.is_some_and(|st| st.open_requests == 1)
				&& item_seat_runs(&s, "book", "reviewer")
					.await
					.first()
					.is_some_and(parked_on_request)
		},
	)
	.await;
	let req_id = open_ids(&ledger(&s).await).remove(0);
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	drive(&s, "both readers finish attempt 1", || async {
		run(&s, reader_a_run.id).await.phase().is_terminal()
			&& run(&s, reader_b_run.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book")["wait_reason"],
		"Judgment Hold"
	);
	assert_eq!(open_ids(&ledger(&s).await), vec![req_id.clone()]);

	// Seed an unrequested stowed saved-layer checkpoint on reader_a: any external
	// storage prefetch touching this item will trigger FileTarget::Request::ask
	// and transition materialization_state from "not_requested" to "pending".
	let (pending_layer_id, pending_checkpoint_id) =
		insert_pending_stowed_checkpoint(&s, reader_a_run.task_id).await;
	assert_eq!(
		checkpoint_materialization_status(&s, pending_checkpoint_id).await,
		("not_requested".to_owned(), None)
	);

	// Apply the repaired revision while keeping req_id open (request justifies
	// the revision without resolving it).
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][3]["model"] = json!("page-model@2.0.0");
	repaired["participants"][3]["why"] =
		json!("Reviewer upgraded to image-capable page-model@2.0.0.");
	let (auth, root) = authority(&s).await;
	auth.team_call(
		&s.runtime,
		&root,
		"topology_apply",
		json!({"revision":1,"document":repaired.to_string(),"request":req_id.as_str()}),
		"apply-repaired-keep-request-open",
	)
	.await
	.unwrap();
	assert_eq!(
		checkpoint_materialization_status(&s, pending_checkpoint_id).await,
		("not_requested".to_owned(), None)
	);

	// 1. queue_resume MUST return the intended explicit-migrate_item refusal
	// without initiating any storage request or returning a storage error.
	let resume_err = auth
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-refused-open-request",
		)
		.await
		.expect_err("queue_resume must refuse while item has an open explicit Conductor Request");
	assert!(
		resume_err
			.to_string()
			.contains("Resolve the item's requests explicitly with migrate_item."),
		"unexpected queue_resume error: {resume_err}"
	);
	assert_eq!(
		checkpoint_materialization_status(&s, pending_checkpoint_id).await,
		("not_requested".to_owned(), None),
		"ineligible queue_resume must not trigger FileTarget::Request::ask"
	);
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book")["attempts"],
		1
	);

	// 2. An ineligible topology_apply (disposition without resolves) MUST also
	// be rejected before initiating any storage request.
	let bad_resolution_err = auth
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({
				"revision": 2,
				"document": repaired.to_string(),
				"dispositions": { req_id.as_str(): "migrate_item" }
			}),
			"bad-resolution-no-resolves",
		)
		.await
		.expect_err("topology_apply with unlisted disposition must be refused");
	assert!(
		refusal_words(&bad_resolution_err).contains(&req_id),
		"unexpected bad resolution error: {bad_resolution_err}"
	);
	assert_eq!(
		checkpoint_materialization_status(&s, pending_checkpoint_id).await,
		("not_requested".to_owned(), None),
		"ineligible topology_apply resolution must not trigger FileTarget::Request::ask"
	);

	// 2b. An otherwise valid resolves/dispositions request with a syntactically
	// decodable, current-revision document that declares an unavailable Agent
	// (while retaining the required unscoped File evidence) MUST return the
	// intended violation without initiating any storage request or changing
	// the item attempt.
	let mut invalid_agent_doc = repaired.clone();
	invalid_agent_doc["participants"][3]["agent"] = json!("nonexistent-agent@9.9.9");
	invalid_agent_doc["participants"][3]["why"] =
		json!("Try unavailable agent while retaining required file evidence.");
	let invalid_agent_resp = auth
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({
				"revision": 2,
				"document": invalid_agent_doc.to_string(),
				"resolves": [req_id.as_str()],
				"dispositions": { req_id.as_str(): "migrate_item" }
			}),
			"invalid-agent-with-valid-migrate-item",
		)
		.await
		.expect("invalid Agent declaration must return a violations payload, not a storage error");
	let violations = invalid_agent_resp["violations"]
		.as_array()
		.expect("expected violations array for invalid Agent declaration");
	assert!(
		violations
			.iter()
			.any(|v| v["code"] == "agent_unavailable" && v["path"] == "/participants/3/agent"),
		"expected agent_unavailable violation on /participants/3/agent: {invalid_agent_resp}"
	);
	assert_eq!(
		checkpoint_materialization_status(&s, pending_checkpoint_id).await,
		("not_requested".to_owned(), None),
		"semantically invalid topology_apply must not trigger FileTarget::Request::ask"
	);
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book")["attempts"],
		1
	);
	assert_eq!(open_ids(&ledger(&s).await), vec![req_id.clone()]);

	// 3. Control: a valid explicit migrate_item while the stowed layer is still
	// pending DOES initiate the saved-layer tree request and fails closed as Stale.
	let mut migrate_doc = repaired.clone();
	migrate_doc["why_entry_exit"] = json!("Explicitly migrate book after upgrading reviewer.");
	let pending_migrate = auth
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({
				"revision": 2,
				"document": migrate_doc.to_string(),
				"resolves": [req_id.as_str()],
				"dispositions": { req_id.as_str(): "migrate_item" }
			}),
			"explicit-migrate-while-stowed-pending",
		)
		.await;
	assert!(
		pending_migrate.is_err(),
		"explicit migrate_item must fail closed while saved-layer tree is pending: {pending_migrate:?}"
	);
	let (mat_state, mat_requested_at) =
		checkpoint_materialization_status(&s, pending_checkpoint_id).await;
	assert_eq!(mat_state, "pending");
	assert!(
		mat_requested_at.is_some(),
		"valid explicit migrate_item must initiate FileTarget::Request::ask"
	);
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book")["attempts"],
		1
	);

	// 4. Once reader_a's saved layer is ready with notes/summary.txt, valid
	// explicit migrate_item proceeds, resolves req_id, reassigns reader_a +
	// reviewer (leaving reader_b untouched), and drives book to real judgment.
	let output_dir = item_record(&s.card().await, PAGES_QUEUE, "book")["output_dir"]
		.as_str()
		.unwrap()
		.to_owned();
	let required_rel = format!(
		"{}notes/summary.txt",
		output_dir.trim_start_matches("/work/")
	);
	let summary_body = "verified summary for explicit migration\n";
	delete_task_layer(&s, pending_layer_id).await;
	seed_saved_layer(
		&s,
		reader_a_run.task_id,
		BTreeMap::from([(required_rel.clone(), summary_body.as_bytes().to_vec())]),
	)
	.await;
	seed_saved_layer(&s, reader_b_run.task_id, BTreeMap::new()).await;
	expire_catalog_page_model_route(&s, "1.0.0").await;

	let migrated = auth
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({
				"revision": 2,
				"document": migrate_doc.to_string(),
				"resolves": [req_id.as_str()],
				"dispositions": { req_id.as_str(): "migrate_item" }
			}),
			"explicit-migrate-ready",
		)
		.await
		.expect("valid explicit migrate_item must succeed once saved layer is ready");
	assert_eq!(migrated["migrated_items"][0]["item"], "book", "{migrated}");
	assert_eq!(migrated["migrated_items"][0]["to_attempt"], 2, "{migrated}");
	assert!(open_ids(&ledger(&s).await).is_empty());

	drive(
		&s,
		"successor reviewer and verified producer reader_a spawn",
		|| async {
			item_seat_runs(&s, "book", "reviewer")
				.await
				.iter()
				.any(|r| r.id != reviewer_run.id)
				&& item_seat_runs(&s, "book", "reader_a")
					.await
					.iter()
					.any(|r| r.id != reader_a_run.id)
		},
	)
	.await;
	assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
	assert_eq!(seat_task_count(&s, "book", "reader_b").await, 1);

	let succ_reader_a = item_seat_runs(&s, "book", "reader_a")
		.await
		.into_iter()
		.find(|r| r.id != reader_a_run.id)
		.unwrap();
	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	show_reference_pages(&s, succ_reviewer.id, &[1], "v1").await;
	seed_saved_layer(
		&s,
		succ_reader_a.task_id,
		BTreeMap::from([(required_rel, summary_body.as_bytes().to_vec())]),
	)
	.await;

	drive(&s, "book reaches judgment and completes", || async {
		let card = s.card().await;
		item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
	})
	.await;
	assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
	let card = s.card().await;
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

#[rstest::rstest]
#[tokio::test]
async fn image_recovery_prefetches_with_explicit_non_queue_work_migration_and_rejects_bad_plan_without_storage_request(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut team =
		three_seat_recovery_topology(vec![json!({"kind":"file","path":"notes/summary.txt"})]);
	team["participants"].as_array_mut().unwrap().push(json!({
		"id": "old_analyst",
		"agent": "research@1.0.0",
		"why": "Analyze auxiliary summary alongside the Work Queue."
	}));
	team["entry_points"] = json!(["feeder", "old_analyst"]);
	team["exit_points"] = json!(["collector", "old_analyst"]);
	team["why_entry_exit"] =
		json!("Feeder runs the queue while old_analyst performs auxiliary analysis.");

	let mut script = Script::team(&[
		"feeder",
		"reader_a",
		"reader_b",
		"reviewer",
		"collector",
		"old_analyst",
		"new_analyst",
	]);
	script.queue_members = ["reader_a", "reader_b", "reviewer"]
		.map(String::from)
		.into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect page 1 and save notes/summary.txt."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.member(
		"old_analyst",
		[call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Hold old_analyst with unfinished work."}),
		)],
	);
	script.member("new_analyst", [say("New analyst finished migrated work.")]);
	script.seat(
		"reader_a",
		"book",
		[
			call(
				"pass",
				json!({"content":"Reader A inspected page 1 and wrote summary.txt."}),
			),
			say("Reader A attempt 1 done."),
			say("Reader A successor regenerated summary.txt."),
		],
	);
	script.seat(
		"reader_b",
		"book",
		[
			call("pass", json!({"content":"Reader B inspected page 1."})),
			say("Reader B attempt 1 done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			call(
				"topology_request",
				json!({"reason":"Reviewer needs an image-capable model for page 1."}),
			),
			call(
				"pass",
				json!({"content":"Reviewer verified page 1 and passed to collector."}),
			),
			say("Reviewer attempt 2 done."),
		],
	);
	script.member("collector", [say("Collector done.")]);

	let (s, _shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;

	drive(
		&s,
		"old_analyst parks with unfinished work and both readers start",
		|| async {
			pending_human_request_matching(&s, "Hold old_analyst with unfinished work.")
				.await
				.is_some() && member_runs(&s, "old_analyst")
				.await
				.first()
				.is_some_and(|r| r.phase() == RunPhase::Waiting && r.lease_owner.is_none())
				&& item_seat_runs(&s, "book", "reader_a").await.len() == 1
				&& item_seat_runs(&s, "book", "reader_b").await.len() == 1
		},
	)
	.await;
	let reader_a_run = item_seat_runs(&s, "book", "reader_a").await.pop().unwrap();
	let reader_b_run = item_seat_runs(&s, "book", "reader_b").await.pop().unwrap();
	show_reference_pages(&s, reader_a_run.id, &[1], "v1").await;
	show_reference_pages(&s, reader_b_run.id, &[1], "v1").await;

	drive(
		&s,
		"reviewer opens explicit TopologyRequest and parks",
		|| async {
			stored(&s).await.is_some_and(|st| st.open_requests == 1)
				&& item_seat_runs(&s, "book", "reviewer")
					.await
					.first()
					.is_some_and(parked_on_request)
		},
	)
	.await;
	let req_id = open_ids(&ledger(&s).await).remove(0);
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	drive(&s, "both readers finish attempt 1", || async {
		run(&s, reader_a_run.id).await.phase().is_terminal()
			&& run(&s, reader_b_run.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book")["wait_reason"],
		"Judgment Hold"
	);

	// Discover the live non-queue Work piece owned by old_analyst.
	let (auth, root) = authority(&s).await;
	let checked = auth
		.team_call(
			&s.runtime,
			&root,
			"topology_check",
			json!({"document": team.to_string()}),
			"inspect-analyst-work-pieces",
		)
		.await
		.unwrap();
	let analyst_piece_id = checked["work_pieces"]
		.as_array()
		.unwrap()
		.iter()
		.find(|p| p["holder"] == "old_analyst")
		.expect("old_analyst must hold an unfinished non-queue Work piece")["id"]
		.as_str()
		.unwrap()
		.to_owned();

	// Target revision removes old_analyst, adds new_analyst, and repairs reviewer.
	// Unmigrated Work fails check_replacement on this doc, while the projected
	// Work after explicit migration passes.
	register_page_model_version(&s, "2.0.0").await;
	let mut next_doc = team.clone();
	next_doc["participants"][3]["model"] = json!("page-model@2.0.0");
	next_doc["participants"][3]["why"] =
		json!("Reviewer upgraded to image-capable page-model@2.0.0.");
	let participants = next_doc["participants"].as_array_mut().unwrap();
	participants.retain(|p| p["id"] != "old_analyst");
	participants.push(json!({
		"id": "new_analyst",
		"agent": "research@1.0.0",
		"why": "Take over unfinished auxiliary analysis from old_analyst."
	}));
	next_doc["entry_points"] = json!(["feeder", "new_analyst"]);
	next_doc["exit_points"] = json!(["collector", "new_analyst"]);
	next_doc["why_entry_exit"] =
		json!("Migrate auxiliary analysis to new_analyst while upgrading reviewer.");

	// 1. Negative control: an invalid explicit migration plan (nonexistent
	// destination holder) combined with a valid migrate_item disposition MUST be
	// refused before touching storage (checkpoint remains not_requested).
	let (pending_layer_id, pending_checkpoint_id) =
		insert_pending_stowed_checkpoint(&s, reader_a_run.task_id).await;
	let bad_plan_err = auth
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({
				"revision": 1,
				"document": next_doc.to_string(),
				"resolves": [req_id.as_str()],
				"dispositions": { req_id.as_str(): "migrate_item" },
				"migration": {
					"id": "bad-analyst-move",
					"reason": "Move analyst work to missing seat.",
					"evidence": "Testing invalid plan preflight rejection.",
					"mappings": [{
						"sources": [analyst_piece_id.as_str()],
						"destinations": [{"holder": "missing_analyst", "instruction": "Continue."}]
					}]
				}
			}),
			"bad-explicit-work-migration",
		)
		.await
		.expect_err("invalid explicit migration plan must be refused");
	assert!(
		bad_plan_err.to_string().contains("missing_analyst")
			|| refusal_words(&bad_plan_err).contains("missing_analyst"),
		"unexpected bad-plan refusal: {bad_plan_err}"
	);
	assert_eq!(
		checkpoint_materialization_status(&s, pending_checkpoint_id).await,
		("not_requested".to_owned(), None),
		"invalid explicit migration plan must not trigger FileTarget::Request::ask"
	);
	assert_eq!(s.card().await["topology"]["revision"], 1);
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book")["attempts"],
		1
	);

	// 2. Positive combined case: replace pending layer with real saved
	// notes/summary.txt on reader_a and apply the valid explicit non-queue Work
	// migration + held-item migrate_item disposition together. Prefetch must
	// project Work::migrate before checking replacement so saved files are
	// fetched, both transitions commit, and book completes real judgment.
	let output_dir = item_record(&s.card().await, PAGES_QUEUE, "book")["output_dir"]
		.as_str()
		.unwrap()
		.to_owned();
	let required_rel = format!(
		"{}notes/summary.txt",
		output_dir.trim_start_matches("/work/")
	);
	let summary_body = "verified summary alongside explicit work migration\n";
	delete_task_layer(&s, pending_layer_id).await;
	seed_saved_layer(
		&s,
		reader_a_run.task_id,
		BTreeMap::from([(required_rel.clone(), summary_body.as_bytes().to_vec())]),
	)
	.await;
	seed_saved_layer(&s, reader_b_run.task_id, BTreeMap::new()).await;
	expire_catalog_page_model_route(&s, "1.0.0").await;

	let applied = auth
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({
				"revision": 1,
				"document": next_doc.to_string(),
				"resolves": [req_id.as_str()],
				"dispositions": { req_id.as_str(): "migrate_item" },
				"migration": {
					"id": "move-analyst-and-recover-book",
					"reason": "Move auxiliary analysis to new_analyst and recover held book.",
					"evidence": "Combined explicit non-queue Work migration with held-item recovery.",
					"mappings": [{
						"sources": [analyst_piece_id.as_str()],
						"destinations": [{"holder": "new_analyst", "instruction": "Continue auxiliary analysis."}]
					}]
				}
			}),
			"valid-combined-work-and-item-migration",
		)
		.await
		.expect("valid explicit non-queue Work migration + migrate_item must prefetch and commit");
	assert_eq!(applied["revision"], 2, "{applied}");
	assert_eq!(
		applied["migration_id"], "move-analyst-and-recover-book",
		"{applied}"
	);
	assert_eq!(applied["migrated_items"][0]["item"], "book", "{applied}");
	assert_eq!(applied["migrated_items"][0]["to_attempt"], 2, "{applied}");
	assert!(open_ids(&ledger(&s).await).is_empty());

	let card = s.card().await;
	assert_eq!(card["topology"]["revision"], 2, "{card}");
	assert!(
		card["migrations"].as_array().is_some_and(|ms| ms
			.iter()
			.any(|m| m["id"] == "move-analyst-and-recover-book")),
		"expected recorded Work migration in Card: {card}"
	);
	assert!(
		!member_runs(&s, "new_analyst").await.is_empty(),
		"new_analyst must be bound after explicit Work migration"
	);

	drive(
		&s,
		"successor reviewer and verified producer reader_a spawn",
		|| async {
			item_seat_runs(&s, "book", "reviewer")
				.await
				.iter()
				.any(|r| r.id != reviewer_run.id)
				&& item_seat_runs(&s, "book", "reader_a")
					.await
					.iter()
					.any(|r| r.id != reader_a_run.id)
		},
	)
	.await;
	assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
	assert_eq!(seat_task_count(&s, "book", "reader_b").await, 1);

	let succ_reader_a = item_seat_runs(&s, "book", "reader_a")
		.await
		.into_iter()
		.find(|r| r.id != reader_a_run.id)
		.unwrap();
	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	show_reference_pages(&s, succ_reviewer.id, &[1], "v1").await;
	seed_saved_layer(
		&s,
		succ_reader_a.task_id,
		BTreeMap::from([(required_rel, summary_body.as_bytes().to_vec())]),
	)
	.await;

	drive(&s, "book reaches judgment and completes", || async {
		let card = s.card().await;
		item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
	})
	.await;
	assert_eq!(item_seat_runs(&s, "book", "reader_b").await.len(), 1);
	let card = s.card().await;
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

#[rstest::rstest]
#[tokio::test]
async fn image_hold_recovery_phase_one_flag_refuses_held_migration_until_enabled(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([{
		"kind":"independent_reading","source":source,"page":1,
		"participants":["reader","reviewer"]
	}]);
	let reading = |text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":1}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read page 1."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat("reader", "book", [reading("Reader v1 page 1.")]);
	script.seat("reviewer", "book", [reading("Reviewer v1 page 1.")]);
	let (s, _shared) = open(&fixture, script).await;
	// Simulate phase-1 reader-first rollout where all image-hold writes stay disabled.
	s.runtime.store.set_image_hold_recovery(false);
	super::topology::register_image_reader(&s).await;
	drive(&s, "both initial readers start", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
			&& item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reader_run = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	show_reference_pages(&s, reader_run.id, &[1], "v1").await;
	drive(&s, "reader commits page 1", || async {
		receipts(&run(&s, reader_run.id).await, "work_return").len() == 1
	})
	.await;
	until_holding(&s).await;

	// Phase 1 must emit NO page_image_mismatch, NO Judgment Hold, and NO
	// queue_hold_fenced key in persisted task_executions.pending recovery JSON.
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(
		item["status"], "running",
		"phase 1 must not enter image hold: {item}"
	);
	assert_ne!(item["wait_reason"], "Judgment Hold", "{item}");
	assert!(
		!item["history"]
			.as_array()
			.unwrap()
			.iter()
			.any(|ev| ev["operation"] == "page_image_mismatch"),
		"phase 1 must not write page_image_mismatch: {item}"
	);
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	for run_id in [reader_run.id, reviewer_run.id] {
		let recovery_json: String = sqlx::query_scalar(
			"SELECT COALESCE(pending->'recovery', '{}'::jsonb)::text FROM task_executions WHERE id = $1",
		)
		.bind(run_id)
		.fetch_one(&mut *tx)
		.await
		.unwrap();
		assert!(
			!recovery_json.contains("queue_hold_fenced"),
			"phase 1 must omit queue_hold_fenced from persisted recovery JSON for {run_id}: {recovery_json}"
		);
	}
	tx.commit().await.unwrap();

	// Enable phase 2: evaluation now enters Judgment Hold and durably fences runs.
	s.runtime.store.set_image_hold_recovery(true);
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(item["status"], "pending", "{item}");
	assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");
	assert!(run(&s, reader_run.id).await.recovery.queue_hold_fenced);
	assert!(run(&s, reviewer_run.id).await.recovery.queue_hold_fenced);

	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-phase-one",
		)
		.await
		.unwrap();

	// Rolling the writer gate back to false refuses held-item recovery migration cleanly.
	s.runtime.store.set_image_hold_recovery(false);
	let refused = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-refused-phase-one",
		)
		.await;
	assert!(
		refused.is_err(),
		"phase-1 rollout flag must refuse held-item recovery migration: {refused:?}"
	);
	let card = s.card().await;
	let item = item_record(&card, PAGES_QUEUE, "book");
	assert_eq!(item["status"], "pending", "{item}");
	assert_eq!(item["wait_reason"], "Judgment Hold", "{item}");
	assert_eq!(item_seat_runs(&s, "book", "reviewer").await.len(), 1);

	// Re-enabling phase 2 allows the exact same recovery migration to proceed cleanly.
	s.runtime.store.set_image_hold_recovery(true);
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-allowed-phase-two",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");
	drive(
		&s,
		"replacement reviewer spawns after phase-2 enablement",
		|| async {
			item_seat_runs(&s, "book", "reviewer")
				.await
				.iter()
				.any(|r| r.id != reviewer_run.id)
		},
	)
	.await;
}

#[rstest::rstest]
#[tokio::test]
async fn revoked_preserved_independent_reading_withdraws_only_revoked_page_and_completes_without_revoked_source(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let ref_source = MediaSourceRef::Reference {
		path: "books/book.pdf".into(),
	};
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the compared pages to collector"});
	team["load_balancing"][0]["evidence_requirements"] = [1, 2]
		.map(|page| {
			json!({"kind":"independent_reading","source":source,"page":page,
				"participants":["reader","reviewer"]})
		})
		.into_iter()
		.collect();
	let reading = |page: u32, text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":source,"page":page}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Read pages 1 and 2."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader",
		"book",
		[
			reading(1, "Reader attempt-1 v1 page 1."),
			reading(2, "Reader attempt-1 v1 page 2."),
			reading(2, "Reader attempt-2 v2 page 2."),
			reading(1, "Reader attempt-3 replacement v1 page 1."),
			call("pass", json!({"content":"Reader finished pages 1 and 2."})),
			say("Reader done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			reading(2, "Reviewer attempt-2 v2 page 2."),
			reading(1, "Reviewer attempt-3 v1 page 1."),
			reading(2, "Reviewer attempt-3 v2 page 2."),
			call(
				"pass",
				json!({"content":"Reviewer finished comparing pages 1 and 2."}),
			),
			say("Reviewer done."),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(&s, "both initial readers start", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
			&& item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reader_run = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	show_reference_pages(&s, reader_run.id, &[1, 2], "v1").await;
	drive(&s, "reader commits v1 pages 1 and 2", || async {
		receipts(&run(&s, reader_run.id).await, "work_return").len() == 2
	})
	.await;
	until_holding(&s).await;

	// First recovery: upgrade reviewer to page-model@2.0.0.
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired_v2 = team.clone();
	repaired_v2["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired_v2.to_string()}),
			"repair-v2-revoked-independent-reading",
		)
		.await
		.unwrap();
	authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-v2-revoked-independent-reading",
		)
		.await
		.unwrap();
	drive(&s, "attempt-2 reviewer spawns", || async {
		item_seat_runs(&s, "book", "reviewer")
			.await
			.iter()
			.any(|r| r.id != reviewer_run.id)
	})
	.await;
	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();
	// Attempt 2: succ_reviewer submits v2 page 2 (withdrawing only page 2), so
	// valid_reader commits v2 page 2 while reader_run still owns v1 page 1.
	show_reference_pages(&s, succ_reviewer.id, &[2], "v2").await;
	drive(&s, "succ_reviewer withdraws page 2", || async {
		!receipts(&run(&s, succ_reviewer.id).await, "work_return").is_empty()
	})
	.await;
	set_run_control(&s, succ_reviewer.id, "PAUSED", "tenant").await;
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	let valid_reader = item_seat_runs(&s, "book", "reader")
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id)
		.expect("valid_reader must spawn for withdrawn page 2");
	assert_eq!(
		valid_reader.context.independent_pages,
		vec![(ref_source.clone(), 2)]
	);
	show_reference_pages(&s, valid_reader.id, &[2], "v2").await;
	drive(&s, "valid_reader commits v2 page 2", || async {
		!receipts(&run(&s, valid_reader.id).await, "work_return").is_empty()
	})
	.await;

	// Second recovery hold on succ_reviewer before page 1.
	pause_run_on_media_route(&s, succ_reviewer.id).await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book")["wait_reason"],
		"Judgment Hold"
	);

	// Revoke ONLY attempt-1 reader_run (the source of page 1); valid_reader (page 2) stays valid.
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO egress_run_revocations (run_id, tenant, revoked_at, reason) \
		 VALUES ($1, 'acme', now(), 'read_refused')",
	)
	.bind(reader_run.id)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	register_page_model_version(&s, "3.0.0").await;
	let mut repaired_v3 = repaired_v2.clone();
	repaired_v3["participants"][2]["model"] = json!("page-model@3.0.0");
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":2,"document":repaired_v3.to_string()}),
			"repair-v3-revoked-independent-reading",
		)
		.await
		.unwrap();
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-v3-revoked-independent-reading",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	// Attempt 3: replacement_reader spawns assigned ONLY revoked page 1 while
	// unchanged valid_reader page 2 stays preserved.
	let replacement_reader = item_seat_runs(&s, "book", "reader")
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id && r.id != valid_reader.id)
		.expect("replacement_reader must spawn for revoked page 1");
	assert_eq!(
		replacement_reader.context.independent_pages,
		vec![(ref_source.clone(), 1)],
		"only revoked page 1 must be reassigned; valid page 2 must be preserved"
	);
	// No ordinary item input or peer message may reach replacement_reader before
	// it commits its new page-1 receipt.
	let pre_receipt_inputs: Vec<String> = s
		.runtime
		.store
		.run_inputs(&TEST_FIXTURE, replacement_reader.id)
		.await
		.unwrap()
		.into_iter()
		.map(|input| input.content)
		.collect();
	assert!(
		!pre_receipt_inputs.iter().any(|text| {
			text.contains("Read pages 1 and 2.")
				|| text.contains("Reviewer attempt-2")
				|| text.contains("Reader attempt-2")
		}),
		"ordinary item or peer input must not leak before replacement_reader commits page 1: {pre_receipt_inputs:?}"
	);

	let succ_reviewer_2 = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id && r.id != succ_reviewer.id)
		.expect("attempt-3 reviewer must spawn");
	// Show ONLY page 1 to replacement_reader (proving page 2 is not re-read).
	show_reference_pages(&s, replacement_reader.id, &[1], "v1").await;
	show_reference_pages(&s, succ_reviewer_2.id, &[1], "v1").await;
	show_reference_pages(&s, succ_reviewer_2.id, &[2], "v2").await;

	drive(
		&s,
		"book completes using replacement page 1 and preserved valid page 2",
		|| async {
			let card = s.card().await;
			item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
		},
	)
	.await;
	assert_eq!(
		receipts(&run(&s, replacement_reader.id).await, "work_return").len(),
		1,
		"replacement_reader must commit only revoked page 1 without re-reading page 2"
	);
	let judge_prompts = shared.lock().unwrap().judge_prompts.clone();
	assert!(
		!judge_prompts.is_empty(),
		"judge must evaluate the completed item"
	);
	let last_judge_prompt = judge_prompts.last().unwrap();
	assert!(
		!last_judge_prompt.contains(&reader_run.id.to_string()),
		"revoked reader_run {} must not appear in judgment packet: {last_judge_prompt}",
		reader_run.id
	);
	assert!(
		last_judge_prompt.contains(&replacement_reader.id.to_string())
			&& last_judge_prompt.contains(&valid_reader.id.to_string()),
		"judgment packet must include both replacement_reader and preserved valid_reader"
	);
	let card = s.card().await;
	let q = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(q["circuit_broken"], false, "{q}");
	assert_eq!(q["failed"], 0, "{q}");
}

async fn show_reference_path_pages(
	s: &Scenario,
	run_id: Uuid,
	path: &str,
	pages: &[u32],
	version: &str,
) {
	let current = run(s, run_id).await;
	let images: Vec<PageImageSelection> = pages
		.iter()
		.map(|page| PageImageSelection {
			visual: None,
			origin: PageImageOrigin::Reference { path: path.into() },
			page_image: format!("png-{path}-{page}-{version}"),
			page: *page,
			source_digest: version.into(),
		})
		.collect();
	let mut context = current.context.clone();
	context.record_accepted_page_images(&images);
	update_run_context(s, run_id, &context).await;
}

async fn seed_drive_entry(s: &Scenario, path: &str, digest_hex_char: char) -> (String, Uuid) {
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	let node: String = sqlx::query_scalar(
		"SELECT name FROM nodes WHERE tenant = 'acme' AND is_default = true LIMIT 1",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	let existing: Option<(Uuid, i64)> =
		sqlx::query_as("SELECT id, head FROM drives WHERE tenant = 'acme' AND node = $1 LIMIT 1")
			.bind(&node)
			.fetch_optional(&mut *tx)
			.await
			.unwrap();
	let (drive_id, version) = match existing {
		Some((id, head)) => {
			let next = head + 1;
			sqlx::query("UPDATE drives SET closed = false, head = $2 WHERE id = $1")
				.bind(id)
				.bind(next)
				.execute(&mut *tx)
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
			.execute(&mut *tx)
			.await
			.unwrap();
			(id, 1)
		}
	};
	sqlx::query(
		"INSERT INTO drive_versions (id,tenant,drive_id,version,author,created_at,change_count) \
		 VALUES ($1,'acme',$2,$3,'person:owner',clock_timestamp(),1)",
	)
	.bind(Uuid::new_v4())
	.bind(drive_id)
	.bind(version)
	.execute(&mut *tx)
	.await
	.unwrap();
	let digest: String = std::iter::repeat_n(digest_hex_char, 64).collect();
	sqlx::query(
		"INSERT INTO core_blobs (tenant,digest,size,storage_generation) VALUES ('acme',$1,4,1) ON CONFLICT DO NOTHING",
	)
	.bind(&digest)
	.execute(&mut *tx)
	.await
	.unwrap();
	let entry_id = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO drive_entries \
		 (id,tenant,drive_id,path,digest,size,media_type,added_in_version,indexed) \
		 VALUES ($1,'acme',$2,$3,$4,4,'application/pdf',$5,false)",
	)
	.bind(entry_id)
	.bind(drive_id)
	.bind(path)
	.bind(&digest)
	.bind(version)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	(node, entry_id)
}

async fn show_drive_page(
	s: &Scenario,
	run_id: Uuid,
	node: &str,
	path: &str,
	entry_id: Uuid,
	page: u32,
	version: &str,
) {
	let current = run(s, run_id).await;
	let mut context = current.context.clone();
	context.record_accepted_page_images(&[PageImageSelection {
		visual: None,
		origin: PageImageOrigin::Drive {
			node: node.into(),
			path: path.into(),
			entry_id,
		},
		page_image: format!("png-{path}-{page}-{version}"),
		page,
		source_digest: version.into(),
	}]);
	update_run_context(s, run_id, &context).await;
}

#[rstest::rstest]
#[tokio::test]
async fn revoking_one_drive_source_withdraws_only_that_sources_page_on_same_run(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// Open a dummy scenario first? No: seed Drive entries right after open, before
	// topology_apply runs, or read default node after open and apply topology with it!
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = replies([call(
		"goal_propose",
		json!({"goal":"Read two Drive files."}),
	)]);
	script.brain = Some(holding());
	let (s, shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	until_holding(&s).await;

	let (node, entry_a) = seed_drive_entry(&s, "books/a.pdf", 'a').await;
	let (_, entry_b) = seed_drive_entry(&s, "books/b.pdf", 'b').await;
	let src_a_json = json!({"kind":"drive","node":node,"path":"books/a.pdf"});
	let src_b_json = json!({"kind":"drive","node":node,"path":"books/b.pdf"});
	let src_a_ref = MediaSourceRef::drive(&node, "books/a.pdf").unwrap();
	let reading = |src: &Value, text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":src,"page":1}}),
		)
	};
	{
		let mut guard = shared.lock().unwrap();
		guard.member(
			"feeder",
			[
				call(
					"queue_enqueue",
					json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
						{"item_id":"book","instruction":"Read page 1 of a.pdf and b.pdf."}
					]}),
				),
				say("Queued book."),
			],
		);
		guard.seat(
			"reader",
			"book",
			[
				reading(&src_a_json, "Reader v1 a.pdf page 1."),
				reading(&src_b_json, "Reader v1 b.pdf page 1."),
				reading(&src_a_json, "Reader replacement v2 a.pdf page 1."),
				call(
					"pass",
					json!({"content":"Reader finished a.pdf and b.pdf."}),
				),
				say("Reader done."),
			],
		);
		guard.seat(
			"reviewer",
			"book",
			[
				reading(&src_a_json, "Reviewer v2 a.pdf page 1."),
				reading(&src_b_json, "Reviewer v1 b.pdf page 1."),
				call(
					"pass",
					json!({"content":"Reviewer finished comparing a.pdf and b.pdf."}),
				),
				say("Reviewer done."),
			],
		);
	}

	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes compared files to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([
		{"kind":"independent_reading","source":src_a_json,"page":1,"participants":["reader","reviewer"]},
		{"kind":"independent_reading","source":src_b_json,"page":1,"participants":["reader","reviewer"]}
	]);
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"document":team.to_string()}),
			"apply-two-drive-sources",
		)
		.await
		.unwrap();
	authority
		.team_call(
			&s.runtime,
			&root,
			"work_handoff",
			json!({"instruction":"Enqueue book."}),
			"handoff-two-drive-sources",
		)
		.await
		.unwrap();

	drive(&s, "both initial readers start", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
			&& item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let reader_run = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	let reviewer_run = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, reviewer_run.id).await;
	show_drive_page(&s, reader_run.id, &node, "books/a.pdf", entry_a, 1, "v1-a").await;
	show_drive_page(&s, reader_run.id, &node, "books/b.pdf", entry_b, 1, "v1-b").await;
	drive(
		&s,
		"single reader Run commits page 1 for both Drive sources a.pdf and b.pdf",
		|| async { receipts(&run(&s, reader_run.id).await, "work_return").len() == 2 },
	)
	.await;

	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book")["wait_reason"],
		"Judgment Hold"
	);

	// Revoke ONLY Drive source a.pdf's entry; b.pdf on the SAME reader_run and SAME page 1 remains valid.
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	assert_eq!(
		sqlx::query("DELETE FROM drive_entries WHERE id = $1")
			.bind(entry_a)
			.execute(&mut *tx)
			.await
			.unwrap()
			.rows_affected(),
		1
	);
	tx.commit().await.unwrap();

	register_page_model_version(&s, "2.0.0").await;
	let mut repaired = team.clone();
	repaired["participants"][2]["model"] = json!("page-model@2.0.0");
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired.to_string()}),
			"repair-reviewer-two-drive-sources",
		)
		.await
		.unwrap();
	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-two-drive-sources",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	let replacement_reader = item_seat_runs(&s, "book", "reader")
		.await
		.into_iter()
		.find(|r| r.id != reader_run.id)
		.expect("replacement_reader must spawn for revoked a.pdf p1");
	// ONLY a.pdf p1 must be assigned; b.pdf p1 on the same Run and same page number must stay preserved!
	assert_eq!(
		replacement_reader.context.independent_pages,
		vec![(src_a_ref, 1)],
		"revoking a.pdf must withdraw only a.pdf p1 and preserve b.pdf p1"
	);
	let succ_reviewer = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != reviewer_run.id)
		.unwrap();

	// Repair Drive authority for a.pdf with a fresh entry, show ONLY a.pdf to
	// replacement_reader, and verify completion preserves b.pdf's original receipt/digest.
	let (_, entry_a2) = seed_drive_entry(&s, "books/a.pdf", 'c').await;
	show_drive_page(
		&s,
		replacement_reader.id,
		&node,
		"books/a.pdf",
		entry_a2,
		1,
		"v2-a",
	)
	.await;
	show_drive_page(
		&s,
		succ_reviewer.id,
		&node,
		"books/a.pdf",
		entry_a2,
		1,
		"v2-a",
	)
	.await;
	show_drive_page(
		&s,
		succ_reviewer.id,
		&node,
		"books/b.pdf",
		entry_b,
		1,
		"v1-b",
	)
	.await;
	drive(
		&s,
		"book completes with replacement a.pdf and preserved b.pdf",
		|| async {
			let card = s.card().await;
			item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
		},
	)
	.await;
	assert_eq!(
		receipts(&run(&s, replacement_reader.id).await, "work_return").len(),
		1,
		"replacement_reader must re-read only a.pdf p1 without duplicating b.pdf p1"
	);
	let last_judge_prompt = shared
		.lock()
		.unwrap()
		.judge_prompts
		.last()
		.cloned()
		.unwrap();
	assert!(
		last_judge_prompt.contains(&reader_run.id.to_string())
			&& last_judge_prompt.contains("v1-b")
			&& last_judge_prompt.contains(&replacement_reader.id.to_string()),
		"judgment packet must preserve b.pdf original receipt/digest alongside replacement a.pdf"
	);
}

#[rstest::rstest]
#[case::valid_standalone_preserved(false)]
#[case::revoked_standalone_reallocated(true)]
#[tokio::test]
async fn mixed_standalone_page_image_and_independent_reading_across_two_recoveries(
	#[case] revoke_standalone: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let standalone_src = json!({"kind":"reference","path":"books/standalone.pdf"});
	let book_src = json!({"kind":"reference","path":"books/book.pdf"});
	let book_ref = MediaSourceRef::Reference {
		path: "books/book.pdf".into(),
	};
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes reviewed pages to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([
		{"kind":"page_image","source":standalone_src,"page":1,"participant":"reader"},
		{"kind":"independent_reading","source":book_src,"page":1,"participants":["reader","reviewer"]},
		{"kind":"independent_reading","source":book_src,"page":2,"participants":["reader","reviewer"]}
	]);
	let reading = |page: u32, text: &str| {
		call(
			"work_return",
			json!({"content":text,"independent_reading":{"source":book_src,"page":page}}),
		)
	};
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect standalone.pdf and read book.pdf p1+p2."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader",
		"book",
		[
			reading(1, "Reader A0 v1 book p1."),
			reading(2, "Reader A0 v1 book p2."),
			reading(1, "Reader A1 v2 book p1."),
			reading(2, "Reader A2 v2 book p2."),
			call("pass", json!({"content":"Reader finished all pages."})),
			say("Reader done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			reading(1, "Reviewer B1 v2 book p1."),
			reading(2, "Reviewer B1 v2 book p2 (withdraws p2)."),
			reading(1, "Reviewer B2 v2 book p1."),
			reading(2, "Reviewer B2 v2 book p2."),
			call("pass", json!({"content":"Reviewer finished all pages."})),
			say("Reviewer done."),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(&s, "both initial readers start", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
			&& item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let a0 = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	let b0 = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, b0.id).await;
	// A0 accepts standalone.pdf p1 + book.pdf p1 & p2.
	show_reference_path_pages(&s, a0.id, "books/standalone.pdf", &[1], "v1").await;
	show_reference_pages(&s, a0.id, &[1, 2], "v1").await;
	drive(&s, "A0 commits book.pdf p1 and p2", || async {
		receipts(&run(&s, a0.id).await, "work_return").len() == 2
	})
	.await;
	until_holding(&s).await;

	// First recovery: B0 -> B1 (page-model@2.0.0); A0 preserved.
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	register_page_model_version(&s, "2.0.0").await;
	let mut repaired_v2 = team.clone();
	repaired_v2["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired_v2.to_string()}),
			"repair-v2-mixed-standalone",
		)
		.await
		.unwrap();
	authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-v2-mixed-standalone",
		)
		.await
		.unwrap();
	let b1 = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != b0.id)
		.unwrap();
	// B1 withdraws book p1 -> A1 spawns for book p1 ONLY and commits v2 book p1.
	show_reference_pages(&s, b1.id, &[1, 2], "v2").await;
	drive(&s, "B1 submits v2 book p1", || async {
		!receipts(&run(&s, b1.id).await, "work_return").is_empty()
	})
	.await;
	set_run_control(&s, b1.id, "PAUSED", "tenant").await;
	testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
		.await
		.unwrap();
	let a1 = item_seat_runs(&s, "book", "reader")
		.await
		.into_iter()
		.find(|r| r.id != a0.id)
		.unwrap();
	show_reference_pages(&s, a1.id, &[1], "v2").await;
	drive(&s, "A1 commits v2 book p1", || async {
		!receipts(&run(&s, a1.id).await, "work_return").is_empty()
	})
	.await;
	// Now B1 submits v2 book p2 (withdrawing A0's book p2 so book p2 is outstanding
	// while A1 holds valid book p1 and A0 still holds standalone.pdf p1), then hits MediaRoute.
	set_run_control(&s, a1.id, "PAUSED", "tenant").await;
	set_run_control(&s, b1.id, "ACTIVE", "tenant").await;
	drive(&s, "B1 withdraws book p2", || async {
		receipts(&run(&s, b1.id).await, "work_return").len() == 2
	})
	.await;
	set_run_control(&s, a1.id, "ACTIVE", "tenant").await;
	pause_run_on_media_route(&s, b1.id).await;
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	assert_eq!(
		item_record(&s.card().await, PAGES_QUEUE, "book")["wait_reason"],
		"Judgment Hold"
	);

	if revoke_standalone {
		// Revoke A0 (the standalone.pdf p1 source) and expire reader's route so
		// recovery refuses rather than silently dropping standalone.pdf p1.
		let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
		sqlx::query("SET LOCAL aidash.scope = 'deployment'")
			.execute(&mut *tx)
			.await
			.unwrap();
		sqlx::query(
			"INSERT INTO egress_run_revocations (run_id, tenant, revoked_at, reason) \
			 VALUES ($1, 'acme', now(), 'read_refused')",
		)
		.bind(a0.id)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	register_page_model_version(&s, "3.0.0").await;
	let mut repaired_v3 = repaired_v2.clone();
	repaired_v3["participants"][2]["model"] = json!("page-model@3.0.0");
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":2,"document":repaired_v3.to_string()}),
			"repair-v3-mixed-standalone",
		)
		.await
		.unwrap();
	if revoke_standalone {
		expire_catalog_page_model_route(&s, "1.0.0").await;
		let refused = authority
			.team_call(
				&s.runtime,
				&root,
				"queue_resume",
				json!({"queue":PAGES_QUEUE}),
				"resume-v3-revoked-standalone",
			)
			.await;
		assert!(
			refused.is_err(),
			"revoked standalone source with expired reader route must refuse recovery: {refused:?}"
		);
		assert_eq!(
			item_record(&s.card().await, PAGES_QUEUE, "book")["wait_reason"],
			"Judgment Hold"
		);
		return;
	}

	let resumed = authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-v3-mixed-standalone",
		)
		.await
		.unwrap();
	assert_eq!(resumed["status"], "resumed", "{resumed}");

	let a2 = item_seat_runs(&s, "book", "reader")
		.await
		.into_iter()
		.find(|r| r.id != a0.id && r.id != a1.id)
		.expect("A2 must spawn for outstanding book p2");
	assert_eq!(
		a2.context.independent_pages,
		vec![(book_ref, 2)],
		"A2 must be assigned ONLY book p2 while A1's book p1 and A0's standalone.pdf p1 stay preserved"
	);
	let b2 = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != b0.id && r.id != b1.id)
		.unwrap();
	// Show ONLY book p2 to A2 (NOT standalone.pdf and NOT book p1!).
	show_reference_pages(&s, a2.id, &[2], "v2").await;
	show_reference_pages(&s, b2.id, &[1, 2], "v2").await;
	drive(
		&s,
		"book completes assembling A0 standalone.pdf, A1 book p1, and A2 book p2",
		|| async {
			let card = s.card().await;
			item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
		},
	)
	.await;
	let last_judge_prompt = shared
		.lock()
		.unwrap()
		.judge_prompts
		.last()
		.cloned()
		.unwrap();
	assert!(
		last_judge_prompt.contains(&a0.id.to_string())
			&& last_judge_prompt.contains(&a1.id.to_string())
			&& last_judge_prompt.contains(&a2.id.to_string()),
		"judgment packet must include A0 (standalone), A1 (book p1), and A2 (book p2)"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn superseded_revoked_standalone_page_image_origin_does_not_block_judgment_after_replacement(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let source = json!({"kind":"reference","path":"books/book.pdf"});
	let mut team = ocr_topology();
	for index in [1, 2] {
		team["participants"][index]["agent"] = json!("page-reader@1.0.0");
		team["participants"][index]["model"] = json!("page-model@1.0.0");
	}
	team["threads"][1]["ask"] = json!([]);
	team["threads"][1]["pass"] = json!([["reader", "reviewer"]]);
	team["threads"][2] = json!({"id":"collect","participants":["reviewer","collector"],
		"writers":["reviewer","collector"],"ask":[],"pass":[["reviewer","collector"]],
		"why":"Reviewer passes the reviewed page to collector"});
	team["load_balancing"][0]["evidence_requirements"] = json!([
		{"kind":"page_image","source":source,"page":1,"participant":"reader"},
		{"kind":"page_image","source":source,"page":1,"participant":"reviewer"}
	]);
	let mut script = Script::team(&["feeder", "reader", "reviewer", "collector"]);
	script.queue_members = ["reader", "reviewer"].map(String::from).into();
	script.conductor = opening(&team);
	script.brain = Some(holding());
	script.member(
		"feeder",
		[
			call(
				"queue_enqueue",
				json!({"queue":PAGES_QUEUE,"wave":"scan","final":true,"items":[
					{"item_id":"book","instruction":"Inspect page 1 image."}
				]}),
			),
			say("Queued book."),
		],
	);
	script.seat(
		"reader",
		"book",
		[
			call("pass", json!({"content":"Reader A0 inspected page 1."})),
			say("Reader A0 done."),
			call("pass", json!({"content":"Reader A1 re-inspected page 1."})),
			say("Reader A1 done."),
		],
	);
	script.seat(
		"reviewer",
		"book",
		[
			call("pass", json!({"content":"Reviewer B2 inspected page 1."})),
			say("Reviewer B2 done."),
		],
	);
	let (s, shared) = open(&fixture, script).await;
	super::topology::register_image_reader(&s).await;
	drive(&s, "A0 starts", || async {
		item_seat_runs(&s, "book", "reader").await.len() == 1
	})
	.await;
	let a0 = item_seat_runs(&s, "book", "reader").await.pop().unwrap();
	show_reference_pages(&s, a0.id, &[1], "v1").await;
	drive(&s, "A0 passes and B0 spawns", || async {
		item_seat_runs(&s, "book", "reviewer").await.len() == 1
	})
	.await;
	let b0 = item_seat_runs(&s, "book", "reviewer").await.pop().unwrap();
	pause_run_on_media_route(&s, b0.id).await;
	drive(&s, "A0 completes", || async {
		run(&s, a0.id).await.phase().is_terminal()
	})
	.await;
	until_holding(&s).await;

	// First recovery hold; revoke A0 BEFORE migration 1 so A1 spawns to replace A0.
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	let mut tx = s.runtime.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO egress_run_revocations (run_id, tenant, revoked_at, reason) \
		 VALUES ($1, 'acme', now(), 'read_refused')",
	)
	.bind(a0.id)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	register_page_model_version(&s, "2.0.0").await;
	let mut repaired_v2 = team.clone();
	repaired_v2["participants"][2]["model"] = json!("page-model@2.0.0");
	let (authority, root) = authority(&s).await;
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":1,"document":repaired_v2.to_string()}),
			"repair-v2-superseded-standalone",
		)
		.await
		.unwrap();
	authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-v2-superseded-standalone",
		)
		.await
		.unwrap();

	// Attempt 2: both A1 (replacing revoked A0) and B1 spawn. A1 accepts page 1 and
	// finishes while B1 hits a second MediaRoute pause before completing.
	let a1 = item_seat_runs(&s, "book", "reader")
		.await
		.into_iter()
		.find(|r| r.id != a0.id)
		.expect("A1 must spawn to replace revoked A0");
	let b1 = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != b0.id)
		.unwrap();
	pause_run_on_media_route(&s, b1.id).await;
	show_reference_pages(&s, a1.id, &[1], "v2").await;
	drive(&s, "A1 completes with replacement PageImage", || async {
		run(&s, a1.id).await.phase().is_terminal()
	})
	.await;

	// Second recovery: A1 moves into preserved_readers alongside older revoked A0!
	for _ in 0..3 {
		testing::work_queue_evaluation_pass(&s.runtime, Utc::now())
			.await
			.unwrap();
	}
	register_page_model_version(&s, "3.0.0").await;
	let mut repaired_v3 = repaired_v2.clone();
	repaired_v3["participants"][2]["model"] = json!("page-model@3.0.0");
	authority
		.team_call(
			&s.runtime,
			&root,
			"topology_apply",
			json!({"revision":2,"document":repaired_v3.to_string()}),
			"repair-v3-superseded-standalone",
		)
		.await
		.unwrap();
	authority
		.team_call(
			&s.runtime,
			&root,
			"queue_resume",
			json!({"queue":PAGES_QUEUE}),
			"resume-v3-superseded-standalone",
		)
		.await
		.unwrap();

	// Attempt 3: reader does not respawn (A1 is authorized in preserved_readers),
	// B2 spawns and completes, and judge succeeds using A1 while excluding revoked A0.
	assert_eq!(item_seat_runs(&s, "book", "reader").await.len(), 2);
	let b2 = item_seat_runs(&s, "book", "reviewer")
		.await
		.into_iter()
		.find(|r| r.id != b0.id && r.id != b1.id)
		.unwrap();
	show_reference_pages(&s, b2.id, &[1], "v2").await;
	drive(
		&s,
		"book completes excluding superseded revoked standalone origin A0",
		|| async {
			let card = s.card().await;
			item_record(&card, PAGES_QUEUE, "book")["status"] == "completed"
		},
	)
	.await;
	let last_judge_prompt = shared
		.lock()
		.unwrap()
		.judge_prompts
		.last()
		.cloned()
		.unwrap();
	assert!(
		!last_judge_prompt.contains(&a0.id.to_string()),
		"superseded revoked A0 must be excluded from judgment packet"
	);
	assert!(
		last_judge_prompt.contains(&a1.id.to_string()),
		"verified replacement A1 must be included in judgment packet"
	);
}
