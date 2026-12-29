//! ADR 0252 E2E tests:
//! - #1414: a standalone External Agent Topology applies and admits without a
//!   synthetic internal Agent subject or `BindingSnapshot`, and enforces live
//!   `agent.execute` Catalog Approval via `UseRecheck`.
//! - #1451, #1938: real workers run Work Queue items over a fake ACP Runner. Two
//!   items share one signed-out account and one item uses a healthy account. The
//!   sign-in owner is cancelled, the server restarts, the other item takes the
//!   sign-in over and resumes, and no prompt is dispatched twice.
//! - #1414, #1938: a standalone seat returns its ACP answer to the Conductor, and
//!   Work Queue items meet a disconnect after the prompt, a used-up allowance, a
//!   rate limit and a declined sign-in.
//! - ADR 0221: `work_handoff` / `Read Recheck` preserves requester visibility
//!   without synthesizing an internal Agent subject.

/// The fake Runner of the Execution Pod tests, for the item seats' Task Pods.
#[path = "../../../execution/capabilities/tests/execution_pods/runner.rs"]
#[allow(dead_code)]
mod pod_runner;

use super::work_queue_items::{
	RouterPlan, install_router, item_record, item_runs_and_tasks, queue_summary,
};
use super::*;
use aidash_application::ports::{
	capabilities::reconciliation::{SignInEnd, SignInStart, SignInWait},
	execution::ExternalAgentSeatHoldState,
};
use aidash_domain::external_agent::{
	AcpProfileKey, ExternalAgentAuthMode, ExternalAgentAuthorizationBasis, HOLD_PROMPT_KIND,
	Harness as AcpHarness, JOBS_PATH, RECONCILIATION_PROMPT_KIND, SIGN_IN_REQUEST_KIND,
};
use aidash_server::authorization::services::execution::{
	testing::{ExternalAccount, message_limit_in_transaction, work_queue_evaluation_pass},
	use_recheck_blocks,
};
use aidash_server::database::native::{query, query_scalar};
use common::native_application as fixture;
use futures_util::FutureExt as _;
use pod_runner::FakeRunner;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use reinhardt_test::msw::{InterceptedRequest, MockResponse, UrlMatcher, rest};
use std::collections::{BTreeMap, BTreeSet};

/// [`FakeRunner::with_staging`] asks its parent module to prepare the process.
/// These seats read the Runner from the Store, so there is nothing to prepare.
fn runner_profile() {}

async fn register_and_approve_external_agent(
	app: &common::TestApplication,
	token: &str,
	node: &aidash_domain::nodes::NodeName,
	id: &str,
	harness: &str,
) {
	let entry = json!({
		"id": id,
		"version": "1.0.0",
		"kind": "external_agent",
		"name": {"en": "Claude Ext"},
		"description": {"en": "ACP external agent seat"},
		"config": {
			"harness": harness,
			"model": "claude-sonnet-4-5",
			"guidance": "Execute delegated seat work deterministically."
		}
	});
	let (status, registered) = common::post(app, token, "/api/registry", entry).await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = common::post(
		app,
		token,
		"/api/authorization/acme/catalog/approvals",
		json!({
			"node": node,
			"approvals": [{
				"entry": {"id": id, "version": "1.0.0"},
				"expected_revision": 0,
				"enabled": true
			}]
		}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
}

async fn set_external_agent_approval(
	app: &common::TestApplication,
	token: &str,
	node: &aidash_domain::nodes::NodeName,
	id: &str,
	expected_revision: i64,
	enabled: bool,
) {
	let (status, updated) = common::post(
		app,
		token,
		"/api/authorization/acme/catalog/approvals",
		json!({
			"node": node,
			"approvals": [{
				"entry": {"id": id, "version": "1.0.0"},
				"expected_revision": expected_revision,
				"enabled": enabled
			}]
		}),
	)
	.await;
	assert_eq!(status, 200, "{updated}");
}

/// One External Agent seat that takes the hand-off and answers it.
fn standalone_topology() -> Value {
	json!({
		"participants": [{
			"id": "worker",
			"external_agent": "claude-ext@1.0.0",
			"why": "Handle delegated task directly over ACP."
		}],
		"threads": [],
		"entry_points": ["worker"],
		"exit_points": ["worker"],
		"why_entry_exit": "Single direct External Agent seat."
	})
}

/// Request `document` as the requester does. The returned model replies let the
/// Conductor apply it and hand `instruction` to its entry points.
async fn request_topology(
	s: &Scenario,
	document: &Value,
	goal: &str,
	instruction: &str,
) -> [Value; 4] {
	let (status, posted) = common::post(
		&s.app,
		&s.token,
		&format!("/api/threads/{}/topology/requests", s.thread),
		json!({"expected_revision": 0, "document": document, "changes": [],
			"reason": "Use the approved External Agents directly.",
			"summary": "Seat the approved External Agents."}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	[
		call(
			"thread_read",
			json!({"kind": "message", "id": posted["message_id"]}),
		),
		call("goal_propose", json!({"goal": goal})),
		call(
			"topology_apply",
			json!({"document": document.to_string(), "revision": 0, "request": posted["message_id"]}),
		),
		call(
			"work_handoff",
			json!({"instruction": instruction, "question": null}),
		),
	]
}

#[rstest::rstest]
#[tokio::test]
async fn standalone_external_agent_topology_admits_without_synthetic_subject_and_rechecks_approval(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	register_and_approve_external_agent(
		&scenario.app,
		&scenario.token,
		&node,
		"claude-ext",
		"claude_code",
	)
	.await;

	let calls = request_topology(
		&scenario,
		&standalone_topology(),
		"Produce the requested report.",
		"Summarize the latest findings.",
	)
	.await;
	scenario.responses.lock().unwrap().extend(
		calls
			.into_iter()
			.chain([say("Handed work to the External Agent seat.")]),
	);

	let conductor = scenario
		.advance_until(|r| {
			matches!(
				r.phase(),
				RunPhase::Waiting | RunPhase::Completed | RunPhase::Failed
			) && r.context.events().any(|e| {
				matches!(
					e,
					aidash_domain::context::ContextEvent::Tool { call, .. }
						if call.name == "work_handoff"
				)
			})
		})
		.await;
	let applied = conductor.context.events().find_map(|event| match event {
		aidash_domain::context::ContextEvent::Tool { call, result, .. }
			if call.name == "topology_apply" =>
		{
			Some(super::receipt(result))
		}
		_ => None,
	});
	assert_eq!(
		applied
			.as_ref()
			.and_then(|v| v.get("revision"))
			.and_then(Value::as_i64),
		Some(1),
		"expected standalone External Agent topology apply to succeed: {applied:?}"
	);

	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let mut tx = scenario.runtime.store.pool.begin(&scope).await.unwrap();
	let worker_run_id: Uuid = query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("agent_id").eq("claude-ext"))
			.and_where(Expr::col("agent_version").eq("1.0.0"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	let row = query(
		&Query::select()
			.expr_as(Expr::col("context"), Alias::new("context"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(worker_run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	let ctx: Value = row.try_get("context").unwrap();
	assert!(
		ctx.get("binding_snapshot").is_none() || ctx["binding_snapshot"].is_null(),
		"direct External Agent seat must not require BindingSnapshot: {ctx}"
	);
	let seat: aidash_domain::external_agent::ExternalAgentSnapshot =
		serde_json::from_value(ctx["external_agent_seat"].clone()).unwrap();
	assert_eq!(seat.entry.id, "claude-ext");
	assert_eq!(seat.entry.version, "1.0.0");
	assert_eq!(seat.harness, AcpHarness::ClaudeCode);
	assert_eq!(seat.auth_mode, ExternalAgentAuthMode::SubscriptionOAuth);
	assert_eq!(
		seat.authorization,
		ExternalAgentAuthorizationBasis::DirectSeat {
			seat_id: "worker".into(),
			topology_revision: 1,
		}
	);

	let grant_row = query(
		&Query::select()
			.columns(["root_subject", "credential_id", "subject_chain"].map(Alias::new))
			.from(Alias::new("authorization_execution"))
			.and_where(Expr::col("run_id").eq(Expr::value(worker_run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	let root_subject: String = grant_row.try_get("root_subject").unwrap();
	let credential_id: Uuid = grant_row.try_get("credential_id").unwrap();
	let subject_chain: Vec<String> = grant_row.try_get("subject_chain").unwrap();
	assert!(!root_subject.is_empty());
	assert!(!credential_id.is_nil());
	assert!(
		!subject_chain
			.iter()
			.any(|s| s.contains("/agents/claude-ext@1.0.0")),
		"subject_chain must never synthesize an internal agent subject: {subject_chain:?}"
	);
	tx.commit().await.unwrap();

	let worker_run = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &scope, worker_run_id)
			.await
	})
	.await
	.unwrap();
	let authorization = aidash_server::authorization::Authorization {
		pool: scenario.runtime.store.pool.clone(),
	};
	let aidash_server::authorization::identity::Actor::Subject(identity) =
		aidash_server::database::test_root(async |outside| {
			authorization.authenticate(outside, &scenario.token).await
		})
		.await
		.unwrap()
	else {
		panic!("requester token authenticates a subject")
	};
	let blocked_while_approved = use_recheck_blocks(
		&scenario.runtime.store,
		&identity,
		subject_chain.clone(),
		&worker_run.metadata(),
		false,
	)
	.await
	.unwrap();
	assert_eq!(
		blocked_while_approved, None,
		"UseRecheck should pass while external_agent has active agent.execute approval"
	);

	set_external_agent_approval(
		&scenario.app,
		&scenario.token,
		&node,
		"claude-ext",
		1,
		false,
	)
	.await;
	let blocked_after_revoke = use_recheck_blocks(
		&scenario.runtime.store,
		&identity,
		subject_chain,
		&worker_run.metadata(),
		false,
	)
	.await
	.unwrap();
	assert_eq!(
		blocked_after_revoke,
		Some(aidash_domain::registry::EntityRef {
			id: "claude-ext".into(),
			version: "1.0.0".into(),
		}),
		"UseRecheck must block External Agent seat immediately after Catalog Approval revocation"
	);
}

// ---------------------------------------------------------------------------
// A fake ACP Runner: accounts, prompt jobs and sign-in jobs
// ---------------------------------------------------------------------------

const PAGES_QUEUE: &str = "pages";
const NOTES_QUEUE: &str = "notes";
const CALLBACK_PORT: u16 = 35_475;
/// The answer of every turn that ends normally.
const FINISHED: &str = "The External Agent finished this item.";

#[derive(Clone, Debug)]
struct AcpJob {
	harness: String,
	operation: String,
	/// The prompt. A sign-in job has none.
	text: String,
	status: &'static str,
	reply: Value,
	/// Whether the adapter got the prompt. This is what may have effects.
	queued: bool,
}

/// How a scripted prompt ends instead of finishing its turn.
#[derive(Clone, Copy, Debug)]
enum Broken {
	/// The connection is lost after the adapter got the prompt.
	Disconnected,
	/// The account's allowance is used up for some seconds more.
	AllowanceExhausted,
	/// The provider asks to come back in a moment.
	RateLimited,
}

impl Broken {
	fn reply(self) -> Value {
		let mut reply = json!({"status":"failed","prompt_queued":false,
			"history_truncated":false,"records":[]});
		match self {
			// Without a session there is no history to read back.
			Self::Disconnected => {
				reply["reason"] = json!("disconnected");
				reply["prompt_queued"] = json!(true);
			}
			Self::AllowanceExhausted => {
				reply["reason"] = json!("allowance_exhausted");
				reply["resets_at_unix"] = json!(Utc::now().timestamp() + 10);
			}
			Self::RateLimited => {
				reply["reason"] = json!("rate_limited");
				reply["retry_after_secs"] = json!(2);
			}
		}
		reply
	}
}

/// The line that names a Work Queue item in the prompt of its seat.
fn item_line(item: &str) -> String {
	format!("Item ID: {item}\n")
}

/// Jobs by id, in the order they were first submitted. Submitting an id again
/// returns the first job, as the Runner's journal does.
#[derive(Default)]
struct AcpHost {
	signed_in: BTreeSet<String>,
	/// By item: how its next prompts end on a signed-in account.
	broken: BTreeMap<String, VecDeque<Broken>>,
	jobs: BTreeMap<Uuid, AcpJob>,
	order: Vec<Uuid>,
}

impl AcpHost {
	fn submit(&mut self, body: &Value) -> Value {
		let id: Uuid = serde_json::from_value(body["operation_id"].clone()).unwrap();
		if !self.jobs.contains_key(&id) {
			let request = &body["job"]["request"];
			let harness = body["job"]["harness"].as_str().unwrap().to_owned();
			let operation = request["operation"].as_str().unwrap().to_owned();
			let text = request["text"].as_str().unwrap_or_default().to_owned();
			let signed_in = self.signed_in.contains(&harness);
			let broken = (operation == "prompt" && signed_in)
				.then(|| {
					self.broken
						.iter_mut()
						.find(|(item, _)| text.contains(&item_line(item)))
						.and_then(|(_, endings)| endings.pop_front())
				})
				.flatten();
			let (status, reply, queued) = match (operation.as_str(), signed_in) {
				("prompt", true) => {
					let reply = broken.map_or_else(|| finished_turn(id), Broken::reply);
					let queued = reply["prompt_queued"] == true;
					("completed", reply, queued)
				}
				("prompt", false) => (
					"completed",
					json!({"status":"failed","reason":"authentication_required",
						"prompt_queued":false,"history_truncated":false,"records":[]}),
					false,
				),
				("authenticate", _) => ("dispatching", Value::Null, false),
				(other, _) => panic!("unexpected ACP operation {other}"),
			};
			self.order.push(id);
			self.jobs.insert(
				id,
				AcpJob {
					harness,
					operation,
					text,
					status,
					reply,
					queued,
				},
			);
		}
		self.observe(id).unwrap()
	}

	fn observe(&self, id: Uuid) -> Option<Value> {
		let job = self.jobs.get(&id)?;
		let mut seen = json!({"operation_id":id,"status":job.status});
		if !job.reply.is_null() {
			seen["reply"] = job.reply.clone();
		}
		Some(seen)
	}

	/// Jobs of one operation, oldest first.
	fn of(&self, operation: &str) -> Vec<(Uuid, &AcpJob)> {
		self.order
			.iter()
			.map(|id| (*id, &self.jobs[id]))
			.filter(|(_, job)| job.operation == operation)
			.collect()
	}

	/// How often the adapter of any account got the prompt for `item`.
	fn queued_prompts(&self, item: &str) -> usize {
		let line = item_line(item);
		self.of("prompt")
			.iter()
			.filter(|(_, job)| job.queued && job.text.contains(&line))
			.count()
	}
}

/// The reply and history of one turn that ended normally.
fn finished_turn(job: Uuid) -> Value {
	let session = format!("session-{job}");
	let record = |sequence: u64, source: &str, method: &str, payload: Value| {
		json!({"actor":"external_agent","source":source,"sequence":sequence,
			"observed_at_unix_ms":Utc::now().timestamp_millis(),"session_id":session,
			"method":method,"payload":payload})
	};
	json!({"status":"stopped","reason":"end_turn","prompt_queued":true,"session":session,
	"agent_name":"fake-adapter","agent_version":"1.0.0","history_truncated":false,
	"records":[
		record(1, "client", "session/prompt", json!({"phase":"queued"})),
		record(2, "live", "session/update", json!({"sessionUpdate":"agent_message_chunk",
			"content":{"type":"text","text":FINISHED}})),
		record(3, "live", "session/prompt", json!({"phase":"response","stopReason":"end_turn"})),
	]})
}

fn challenge_url(job: Uuid) -> String {
	format!(
		"https://claude.ai/oauth/authorize?response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A{CALLBACK_PORT}%2Fcallback&state={job}"
	)
}

fn not_found() -> MockResponse {
	MockResponse::json(json!({"code":"external_job_not_found","message":"no such job"}))
		.with_status(404)
}

/// Serve the External Agent routes of `runner` from `host`.
fn install_acp(runner: &FakeRunner, host: &Arc<Mutex<AcpHost>>) {
	runner
		.worker
		.handle(rest::get(JOBS_PATH).respond_with(|_: &InterceptedRequest| {
			MockResponse::json(
				json!({"protocol":"aidash-external-agent-jobs/1","verified":true,
				"sign_in":true,"capabilities":{"profile_modes":["master_serialized"],
					"snapshot_strategy":"serialized","structured_failures":true,
					"credential_generation":true,"gateway_ephemeral_profile":false}}),
			)
		}));
	let state = host.clone();
	runner.worker.handle(rest::post(JOBS_PATH).respond_with(
		move |request: &InterceptedRequest| {
			let body = request.body_json::<Value>().unwrap();
			MockResponse::json(state.lock().unwrap().submit(&body))
		},
	));
	let job_of = |request: &InterceptedRequest| -> (Uuid, String) {
		let path = request.url.split('?').next().unwrap();
		let rest = path.split_once(&format!("{JOBS_PATH}/")).unwrap().1;
		let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
		(id.parse().unwrap(), action.to_owned())
	};
	let state = host.clone();
	runner.worker.handle(
		rest::get(UrlMatcher::regex(&format!(
			"^{JOBS_PATH}/[0-9a-f-]+(/auth)?$"
		)))
		.respond_with(move |request: &InterceptedRequest| {
			let (id, action) = job_of(request);
			let host = state.lock().unwrap();
			if action.is_empty() {
				return host.observe(id).map_or_else(not_found, MockResponse::json);
			}
			match host.jobs.get(&id) {
				Some(job) if job.operation == "authenticate" && job.status == "dispatching" => {
					MockResponse::json(json!({"flow":"loopback_redirect","harness":job.harness,
						"authorization_url":challenge_url(id),"callback_host":"localhost",
						"callback_port":CALLBACK_PORT,"callback_path":"/callback"}))
				}
				_ => not_found(),
			}
		}),
	);
	let state = host.clone();
	runner.worker.handle(
		rest::post(UrlMatcher::regex(&format!(
			"^{JOBS_PATH}/[0-9a-f-]+/(cancel|ack|auth/callback)$"
		)))
		.respond_with(move |request: &InterceptedRequest| {
			let (id, action) = job_of(request);
			let mut host = state.lock().unwrap();
			let Some(job) = host.jobs.get_mut(&id) else {
				return not_found();
			};
			match action.as_str() {
				"ack" => return MockResponse::json(json!({"acknowledged":true})),
				"cancel" => {
					if job.status == "dispatching" {
						job.status = "cancelled";
					}
				}
				_ => {
					assert_eq!(job.operation, "authenticate");
					job.status = "completed";
					job.reply = json!({"status":"authenticated","prompt_queued":false,
						"history_truncated":false,"records":[]});
					let harness = job.harness.clone();
					host.signed_in.insert(harness);
					return MockResponse::json(json!({"accepted":true}));
				}
			}
			MockResponse::json(host.observe(id).unwrap())
		}),
	);
}

// ---------------------------------------------------------------------------
// Fixtures: an application whose Store reaches the fake Runner
// ---------------------------------------------------------------------------

#[rstest::fixture]
fn acp_host() -> Arc<Mutex<AcpHost>> {
	Arc::default()
}

#[rstest::fixture]
fn acp_runner(acp_host: Arc<Mutex<AcpHost>>) -> Arc<FakeRunner> {
	let runner = FakeRunner::with_staging();
	runner.lock().instance = Some(Uuid::from_u128(2_076));
	install_acp(&runner, &acp_host);
	runner
}

#[rstest::fixture]
fn runner_storage(
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) -> Arc<tempfile::TempDir> {
	Arc::new(directory)
}

#[rstest::fixture]
fn acp_runtime(
	acp_runner: Arc<FakeRunner>,
	runner_storage: Arc<tempfile::TempDir>,
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	async move {
		let mut owner = runtime.await;
		let profile = aidash_server::capabilities::Profile {
			admission: true,
			outbound_origins: vec!["https://example.com".into()],
			storage: runner_storage.path().to_owned(),
			runner: Some(
				serde_json::from_value(json!({
					"endpoint": acp_runner.start().await, "image": "stub",
					"runtime_class": "stub", "namespace": "stub", "external_agent_jobs": true,
				}))
				.unwrap(),
			),
			..Default::default()
		};
		let (capabilities, runner_fixture) = common::runner_stub(profile).await;
		owner.federation.store.capabilities = capabilities;
		owner.runner_fixture = Some(Arc::new(runner_fixture));
		owner
	}
	.boxed()
	.shared()
}

/// The server's supervised capability loops.
struct Operations {
	stop: tokio::sync::watch::Sender<bool>,
	handle: tokio::task::JoinHandle<aidash_server::Result<()>>,
}

impl Operations {
	fn start(runtime: &Federation) -> Self {
		let (stop, receiver) = tokio::sync::watch::channel(false);
		Self {
			stop,
			handle: tokio::spawn(aidash_server::capabilities::operations::run(
				runtime.store.clone(),
				receiver,
			)),
		}
	}

	/// Let the pass in flight end, so the next process starts from saved state.
	async fn stop(self) {
		self.stop.send(true).unwrap();
		self.handle.await.unwrap().unwrap();
	}
}

/// Run the worker and, when it has nothing to do, the queue evaluator, until
/// `done`. The operations loop works beside them on its own clock.
async fn drive_until<F, Fut>(s: &Scenario, host: &Mutex<AcpHost>, what: &str, mut done: F)
where
	F: FnMut() -> Fut,
	Fut: Future<Output = bool>,
{
	let worker = Harness {
		federation: s.runtime.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
	while !done().await {
		if tokio::time::Instant::now() >= deadline {
			let jobs = format!("{:?}", host.lock().unwrap().jobs);
			panic!(
				"never reached: {what}; jobs={jobs}; card={}",
				s.card().await
			);
		}
		if !Box::pin(worker.worker_once()).await.unwrap() {
			Box::pin(work_queue_evaluation_pass(&s.runtime, Utc::now()))
				.await
				.unwrap();
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
	}
}

fn has_items(card: &Value, queue: &str, count: usize) -> bool {
	card["work_queues"].as_array().is_some_and(|queues| {
		queues.iter().any(|row| {
			row["queue"] == queue
				&& row["items"]
					.as_array()
					.is_some_and(|items| items.len() == count)
		})
	})
}

/// Open sign-in requests as `(request, run)`.
async fn open_sign_ins(s: &Scenario) -> Vec<(Uuid, Uuid)> {
	let sql = Query::select()
		.columns(["id", "run_id"].map(Alias::new))
		.from(Alias::new("human_requests"))
		.and_where(Expr::col("kind").eq(SIGN_IN_REQUEST_KIND))
		.and_where(Expr::col("response").is_null())
		.to_string(PostgresQueryBuilder);
	query(&sql)
		.fetch_all(s.runtime.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap()
		.iter()
		.map(|row| (row.try_get("id").unwrap(), row.try_get("run_id").unwrap()))
		.collect()
}

/// Open requests of the kind that a prompt names, such as a reconciliation.
async fn open_confirmations(s: &Scenario, kind: &str) -> Vec<(Uuid, Value)> {
	let sql = Query::select()
		.columns(["id", "prompt"].map(Alias::new))
		.from(Alias::new("human_requests"))
		.and_where(Expr::col("kind").eq("CONFIRMATION"))
		.and_where(Expr::col("response").is_null())
		.to_string(PostgresQueryBuilder);
	query(&sql)
		.fetch_all(s.runtime.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap()
		.iter()
		.filter_map(|row| {
			let prompt: String = row.try_get("prompt").unwrap();
			let prompt: Value = serde_json::from_str(&prompt).ok()?;
			(prompt["kind"] == kind).then(|| (row.try_get("id").unwrap(), prompt))
		})
		.collect()
}

async fn answer(s: &Scenario, request: Uuid, answer: Value) {
	let (status, answered) = common::post(
		&s.app,
		&s.token,
		&format!("/api/human-requests/{request}/answer"),
		answer,
	)
	.await;
	assert_eq!(status, 200, "{answered}");
}

/// What the seats' Operations told the scaler of their queue, sorted by kind.
async fn load_signals(s: &Scenario) -> Vec<String> {
	let sql = Query::select()
		.column(Alias::new("kind"))
		.from(Alias::new("external_agent_aimd_signals"))
		.to_string(PostgresQueryBuilder);
	let mut kinds: Vec<String> = query_scalar(&sql)
		.scalar_all(s.runtime.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	kinds.sort();
	kinds
}

/// Seat both External Agents in their queues. The Feeder submits `p1`, `p2` and
/// `n1`, and the Collector takes each finished item.
async fn start_two_queues(s: &Scenario) {
	// The first wave hands nothing off, or the Feeder would wait for its results.
	let wave = |queue: &str, items: Value| {
		call(
			"queue_enqueue",
			json!({"queue": queue, "wave": format!("{queue}-wave"),
				"final": queue == NOTES_QUEUE, "items": items}),
		)
	};
	start_two_queues_with(
		s,
		[
			wave(
				PAGES_QUEUE,
				json!([{"item_id": "p1", "instruction": "Write page one."},
					{"item_id": "p2", "instruction": "Write page two."}]),
			),
			wave(
				NOTES_QUEUE,
				json!([{"item_id": "n1", "instruction": "Write the note."}]),
			),
		],
	)
	.await;
}

/// As [`start_two_queues`], with the Feeder's own calls.
async fn start_two_queues_with(s: &Scenario, waves: [Value; 2]) {
	raise_scratch_limits(s).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	for (id, harness) in [("claude-ext", "claude_code"), ("codex-ext", "codex")] {
		register_and_approve_external_agent(&s.app, &s.token, &node, id, harness).await;
	}
	let calls = request_topology(
		s,
		&two_account_topology(),
		"Write the pages and the note.",
		"Write both pages and the note.",
	)
	.await;
	let mut plan = RouterPlan::new(&["writer", "noter"], &["feeder", "collector"]);
	plan.conductor = VecDeque::from(calls);
	plan.conductor
		.extend((0..12).map(|_| say("The queues are still working.")));
	let mut feeder = VecDeque::from(waves);
	feeder.extend((0..12).map(|_| say("Both waves are submitted.")));
	plan.members.insert("feeder".into(), feeder);
	plan.members.insert(
		"collector".into(),
		(0..12)
			.map(|_| {
				call(
					"work_return",
					json!({"content": "Collected a finished item."}),
				)
			})
			.collect(),
	);
	install_router(s, Arc::new(Mutex::new(plan)));
}

/// The two queues, each with one External Agent seat on its own account.
fn two_account_topology() -> Value {
	json!({
		"participants": [
			{"id": "feeder", "agent": "research@1.0.0", "why": "Enqueue both waves"},
			{"id": "writer", "external_agent": "claude-ext@1.0.0", "why": "Write each page over ACP"},
			{"id": "noter", "external_agent": "codex-ext@1.0.0", "why": "Write each note over ACP"},
			{"id": "collector", "agent": "research@1.0.0", "why": "Collect finished items"}
		],
		"threads": [
			{"id": "feed_pages", "participants": ["feeder", "writer"], "writers": ["feeder", "writer"],
				"ask": [], "pass": [["feeder", "writer"]], "why": "Submit pages"},
			{"id": "feed_notes", "participants": ["feeder", "noter"], "writers": ["feeder", "noter"],
				"ask": [], "pass": [["feeder", "noter"]], "why": "Submit notes"},
			{"id": "collect_pages", "participants": ["writer", "collector"], "writers": ["writer", "collector"],
				"ask": [], "pass": [["writer", "collector"]], "why": "Deliver pages"},
			{"id": "collect_notes", "participants": ["noter", "collector"], "writers": ["noter", "collector"],
				"ask": [], "pass": [["noter", "collector"]], "why": "Deliver notes"}
		],
		"load_balancing": [
			{"queue": PAGES_QUEUE, "members": ["writer"], "completion_criteria": "Write the page.",
				"why": "Isolate each page"},
			{"queue": NOTES_QUEUE, "members": ["noter"], "completion_criteria": "Write the note.",
				"why": "Keep notes apart from pages"}
		],
		"entry_points": ["feeder"],
		"exit_points": ["collector"],
		"why_entry_exit": "Feeder enqueues and Collector returns the finished items."
	})
}

/// Give the default Scratch Space room for every item's Pod, so an item waits
/// for its account and never for capacity.
async fn raise_scratch_limits(s: &Scenario) {
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, spaces) = common::get(
		&s.app,
		&s.token,
		&format!("/api/scratch-spaces?node={node}"),
	)
	.await;
	assert_eq!(status, 200, "{spaces}");
	let space = spaces
		.as_array()
		.unwrap()
		.iter()
		.find(|space| space["is_default"] == true)
		.unwrap();
	let pod = aidash_domain::scratch::execution_pod::PodCapacity::default();
	let mut settings = space["settings"].clone();
	settings["cpu_millis"] = json!(pod.cpu_millis * 8);
	settings["memory_bytes"] = json!(pod.memory_bytes * 8);
	settings["capacity_bytes"] = json!(pod.storage_bytes * 8);
	let (status, saved) = common::request(
		&s.app,
		&s.token,
		"PUT",
		&format!(
			"/api/scratch-spaces/{}/settings",
			space["id"].as_str().unwrap()
		),
		json!({"revision": space["revision"], "settings": settings}),
	)
	.await;
	assert_eq!(status, 200, "{saved}");
}

/// #1451 and #1938 through the real worker, operations loop, queue evaluator and
/// HTTP API. Only the model provider and the Runner's wire protocol are fakes.
///
/// 1. `p1` and `p2` need the signed-out Claude Code account. One of them opens
///    the only sign-in and the other joins its hold. `n1` completes on the Codex
///    account meanwhile.
/// 2. A person cancels the item that owns the sign-in.
/// 3. The server restarts before the hand-over is settled.
/// 4. The other item takes the sign-in over. The person completes it through the
///    callback relay, and that item resumes and completes.
/// 5. Every completed item's prompt reached its adapter exactly once, and the
///    cancelled item's never did.
#[rstest::rstest]
#[tokio::test]
async fn shared_sign_in_hold_survives_cancelling_its_owner_and_a_restart_without_a_second_dispatch(
	acp_host: Arc<Mutex<AcpHost>>,
	#[from(acp_runner)]
	#[with(acp_host.clone())]
	_runner: Arc<FakeRunner>,
	_runner_storage: Arc<tempfile::TempDir>,
	#[from(acp_runtime)]
	#[with(_runner.clone(), _runner_storage.clone())]
	_runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	fixture: common::ApplicationFixture,
) {
	acp_host.lock().unwrap().signed_in.insert("codex".into());
	let mut scenario = Scenario::open(&fixture, false, vec![]).await;
	start_two_queues(&scenario).await;

	// 1. The healthy account finishes its item while both pages wait together.
	let operations = Operations::start(&scenario.runtime);
	drive_until(
		&scenario,
		&acp_host,
		"n1 completed while one page signs in and the other waits for it",
		|| async {
			let card = scenario.card().await;
			has_items(&card, NOTES_QUEUE, 1)
				&& has_items(&card, PAGES_QUEUE, 2)
				&& item_record(&card, NOTES_QUEUE, "n1")["status"] == "completed"
				&& acp_host.lock().unwrap().of("prompt").len() == 3
				&& queue_summary(&card, PAGES_QUEUE)["waiting_outage"] == 1
				&& open_sign_ins(&scenario).await.len() == 1
		},
	)
	.await;
	let card = scenario.card().await;
	let pages = queue_summary(&card, PAGES_QUEUE);
	let holds = pages["profile_holds"].as_array().unwrap();
	assert_eq!(holds.len(), 1, "one hold for the account: {pages}");
	assert_eq!(holds[0]["kind"], "sign_in");
	// The sign-in's owner keeps its job open; the other page waits for it.
	assert_eq!(pages["running"], 1, "{pages}");
	assert_eq!(pages["circuit_broken"], false, "{pages}");
	assert!(
		queue_summary(&card, NOTES_QUEUE)["profile_holds"].is_null(),
		"the Codex account is not held: {card}"
	);
	let first_login = {
		let host = acp_host.lock().unwrap();
		let logins = host.of("authenticate");
		assert_eq!(logins.len(), 1, "one sign-in for both pages: {logins:?}");
		assert_eq!(
			(host.queued_prompts("p1"), host.queued_prompts("p2")),
			(0, 0)
		);
		logins[0].0
	};

	// 2. Cancel the item that owns the sign-in.
	let (first_request, owner_run) = open_sign_ins(&scenario).await[0];
	let (_, p1_runs) = item_runs_and_tasks(&scenario, PAGES_QUEUE, "p1").await;
	let (owner, waiter) = if p1_runs.iter().any(|run| run.id == owner_run) {
		("p1", "p2")
	} else {
		("p2", "p1")
	};
	let (status, cancelled) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/executions/{owner_run}/control"),
		json!({"action": "cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{cancelled}");

	// 3. Restart: only what is saved can hand the sign-in over.
	operations.stop().await;
	scenario.runtime = Federation::inject(&fixture.application.context)
		.await
		.unwrap();
	let operations = Operations::start(&scenario.runtime);

	// 4. The other item becomes the sign-in's owner.
	drive_until(
		&scenario,
		&acp_host,
		"the waiting item opened its own sign-in",
		|| async {
			let card = scenario.card().await;
			item_record(&card, PAGES_QUEUE, owner)["status"] == "cancelled"
				&& open_sign_ins(&scenario)
					.await
					.iter()
					.any(|(request, _)| *request != first_request)
		},
	)
	.await;
	let open = open_sign_ins(&scenario).await;
	assert_eq!(
		open.len(),
		1,
		"the cancelled Run's request is closed: {open:?}"
	);
	let (request, next_owner) = open[0];
	assert_ne!(request, first_request);
	let (_, runs) = item_runs_and_tasks(&scenario, PAGES_QUEUE, waiter).await;
	assert!(
		runs.iter().any(|run| run.id == next_owner),
		"{waiter} owns the sign-in now"
	);
	let login = {
		let host = acp_host.lock().unwrap();
		let logins = host.of("authenticate");
		assert_eq!(
			logins.len(),
			2,
			"one more sign-in, not one per wake: {logins:?}"
		);
		assert_eq!(host.jobs[&first_login].status, "cancelled");
		assert_eq!(host.queued_prompts(waiter), 0);
		logins[1].0
	};
	let path = format!("/api/human-requests/{request}/external-agent-sign-in");
	let (status, challenge) = common::get(&scenario.app, &scenario.token, &path).await;
	assert_eq!(status, 200, "{challenge}");
	assert_eq!(challenge["authorization_url"], challenge_url(login));
	let (status, accepted) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("{path}/callback"),
		json!({"callback_url":
			format!("http://localhost:{CALLBACK_PORT}/callback?code=one-use&state={login}")}),
	)
	.await;
	assert_eq!(status, 200, "{accepted}");

	drive_until(
		&scenario,
		&acp_host,
		"the remaining page completed and no hold is left",
		|| async {
			let card = scenario.card().await;
			let pages = queue_summary(&card, PAGES_QUEUE);
			item_record(&card, PAGES_QUEUE, waiter)["status"] == "completed"
				&& pages["profile_holds"].is_null()
				&& open_sign_ins(&scenario).await.is_empty()
		},
	)
	.await;

	// 5. Nothing ran twice, also after more passes find nothing left to do.
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..5 {
		Box::pin(tick(&worker)).await;
		Box::pin(work_queue_evaluation_pass(&scenario.runtime, Utc::now()))
			.await
			.unwrap();
	}
	operations.stop().await;
	let card = scenario.card().await;
	let pages = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(
		(&pages["completed"], &pages["cancelled"]),
		(&json!(1), &json!(1))
	);
	assert_eq!(item_record(&card, NOTES_QUEUE, "n1")["status"], "completed");
	let host = acp_host.lock().unwrap();
	assert_eq!(host.queued_prompts("n1"), 1);
	assert_eq!(host.queued_prompts(waiter), 1);
	assert_eq!(host.queued_prompts(owner), 0);
	assert_eq!(host.of("authenticate").len(), 2);
	assert_eq!(
		host.jobs.values().filter(|job| job.queued).count(),
		2,
		"only the two completed items had effects: {:?}",
		host.jobs
	);
}

/// #1767: a Feeder writes a manifest and submits it before anything folds into
/// the Space Base. Both kinds of named source are read from its own Task Layer.
#[rstest::rstest]
#[tokio::test]
async fn a_feeder_submits_the_files_in_its_own_layer(
	acp_host: Arc<Mutex<AcpHost>>,
	#[from(acp_runner)]
	#[with(acp_host.clone())]
	runner: Arc<FakeRunner>,
	_runner_storage: Arc<tempfile::TempDir>,
	#[from(acp_runtime)]
	#[with(runner.clone(), _runner_storage.clone())]
	_runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	fixture: common::ApplicationFixture,
) {
	acp_host
		.lock()
		.unwrap()
		.signed_in
		.extend(["claude_code".into(), "codex".into()]);
	runner.lock().files.extend([
		(
			"shared/pages.json".into(),
			json!({"items": [
				{"item_id": "p1", "instruction": "Write page one."},
				{"item_id": "p2", "instruction": "Write page two."}
			]})
			.to_string()
			.into_bytes(),
		),
		("shared/notes/first.md".into(), b"note".to_vec()),
		("shared/notes/skip.txt".into(), b"no note".to_vec()),
	]);
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	let wave = |queue: &str, source: Value| {
		call(
			"queue_enqueue",
			json!({"queue": queue, "final": queue == NOTES_QUEUE, "source": source}),
		)
	};
	start_two_queues_with(
		&scenario,
		[
			wave(
				PAGES_QUEUE,
				json!({"manifest_path": "/work/shared/pages.json"}),
			),
			wave(NOTES_QUEUE, json!({"glob": "shared/notes/*.md"})),
		],
	)
	.await;
	let operations = Operations::start(&scenario.runtime);
	drive_until(
		&scenario,
		&acp_host,
		"both waves come from the Feeder's files",
		|| async {
			let card = scenario.card().await;
			has_items(&card, PAGES_QUEUE, 2) && has_items(&card, NOTES_QUEUE, 1)
		},
	)
	.await;
	operations.stop().await;
	let card = scenario.card().await;
	for (queue, item) in [
		(PAGES_QUEUE, "p1"),
		(PAGES_QUEUE, "p2"),
		(NOTES_QUEUE, "0001-shared-notes-first.md"),
	] {
		assert!(!item_record(&card, queue, item).is_null(), "{item}: {card}");
	}
}

/// #1414: the hand-off reaches the adapter once, and its answer reaches the
/// Conductor without a model call for the seat.
#[rstest::rstest]
#[case::ordinary(false)]
#[case::hidden_child(true)]
#[tokio::test]
async fn a_standalone_seat_runs_its_hand_off_over_acp_and_returns_the_answer(
	acp_host: Arc<Mutex<AcpHost>>,
	#[from(acp_runner)]
	#[with(acp_host.clone())]
	_runner: Arc<FakeRunner>,
	_runner_storage: Arc<tempfile::TempDir>,
	#[from(acp_runtime)]
	#[with(_runner.clone(), _runner_storage.clone())]
	_runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	fixture: common::ApplicationFixture,
	#[case] hidden_child: bool,
) {
	acp_host
		.lock()
		.unwrap()
		.signed_in
		.insert("claude_code".into());
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	raise_scratch_limits(&scenario).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	register_and_approve_external_agent(
		&scenario.app,
		&scenario.token,
		&node,
		"claude-ext",
		"claude_code",
	)
	.await;
	let calls = request_topology(
		&scenario,
		&standalone_topology(),
		"Produce the requested report.",
		"Summarize the latest findings.",
	)
	.await;
	let mut plan = RouterPlan::new(&[], &[]);
	plan.conductor = VecDeque::from(calls);
	plan.conductor
		.extend((0..12).map(|_| say("The report is on its way.")));
	install_router(&scenario, Arc::new(Mutex::new(plan)));

	let operations = Operations::start(&scenario.runtime);
	if hidden_child {
		let seat = || async {
			aidash_server::database::test_root(async |outside| {
				scenario.runtime.store.runs(outside, &TEST_FIXTURE).await
			})
			.await
			.unwrap()
			.into_iter()
			.find(|run| run.agent_id == "claude-ext")
		};
		drive_until(&scenario, &acp_host, "the seat was admitted", || async {
			seat().await.is_some()
		})
		.await;
		let admitted = seat().await.unwrap();
		let (status, child) = common::post(
			&scenario.app, &scenario.token,
			&format!("/api/threads/{}/tasks", admitted.thread_id),
			json!({"parent_id":admitted.task_id,"title":"Private ACP review","description":"Review separately"}),
		).await;
		assert_eq!(status, 200, "{child}");
		let child_id: Uuid = serde_json::from_value(child["id"].clone()).unwrap();
		drive_until(
			&scenario,
			&acp_host,
			"the seat awaits resolution without ending",
			|| async {
				let current = seat().await.unwrap();
				assert!(!current.phase().is_terminal(), "{:?}", current.causes);
				matches!(&current.state, aidash_domain::RunState::Waiting(wait)
				if matches!(wait.as_ref(), aidash_domain::WaitingState::Human {answer_by: None,resume:aidash_domain::run_state::ResumeState::ToolCall(_), ..}))
			},
		)
		.await;
		let current = seat().await.unwrap();
		let aidash_domain::RunState::Waiting(wait) = &current.state else {
			panic!("expected a human wait");
		};
		let request_id = wait.request_id().expect("human request");
		assert_eq!(
			aidash_server::database::test_root(async |outside| scenario
				.runtime
				.store
				.task(outside, &TEST_FIXTURE, child_id)
				.await)
			.await
			.unwrap()
			.status,
			aidash_domain::TaskStatus::Open
		);
		assert!(
			!aidash_server::database::test_root(async |outside| scenario
				.runtime
				.store
				.task(outside, &TEST_FIXTURE, admitted.task_id)
				.await)
			.await
			.unwrap()
			.status
			.is_terminal()
		);
		let messages = aidash_server::database::test_root(async |outside| {
			scenario
				.runtime
				.store
				.snapshot(outside, &TEST_FIXTURE, admitted.thread_id)
				.await
		})
		.await
		.unwrap()
		.messages;
		assert!(messages.iter().all(|message| {
			message
				.completion
				.as_ref()
				.is_none_or(|completion| completion.task_id != admitted.task_id)
		}));
		let (status, result) = common::post(
			&scenario.app,
			&scenario.token,
			&format!("/api/tasks/{child_id}/abandon"),
			json!({"revision":child["revision"],"reason":"Reviewed separately"}),
		)
		.await;
		assert_eq!(status, 200, "{result}");
		answer(
			&scenario,
			request_id,
			json!({"answer":"Continue with the existing ACP result"}),
		)
		.await;
		drive_until(
			&scenario,
			&acp_host,
			"the original seat completed after intervention",
			|| async {
				let current = seat().await.unwrap();
				if current.phase().is_terminal() {
					assert_eq!(current.phase(), RunPhase::Completed, "{:?}", current.causes);
					return true;
				}
				false
			},
		)
		.await;
	}
	drive_until(
		&scenario,
		&acp_host,
		"the Conductor read the seat's answer",
		|| async {
			scenario
				.requests
				.lock()
				.unwrap()
				.iter()
				.any(|request| request.to_string().contains(FINISHED))
		},
	)
	.await;
	operations.stop().await;
	let host = acp_host.lock().unwrap();
	let prompts = host.of("prompt");
	assert_eq!(prompts.len(), 1, "{prompts:?}");
	assert!(prompts[0].1.queued);
	assert!(
		prompts[0].1.text.contains("Summarize the latest findings."),
		"{prompts:?}"
	);
}

/// A seat's Run has no Binding snapshot (ADR 0252). Its messages have the fixed
/// ceiling, and a person can still open its details.
async fn expect_seat_without_a_snapshot(s: &Scenario, seat: &Run) {
	const CEILING: usize = 16_384;
	assert!(seat.context.is_external_agent_seat());
	assert!(seat.context.binding_snapshot.is_none());
	let limit = aidash_server::database::test_root(async |outside| {
		s.runtime.run_message_limit(outside, seat).await
	})
	.await;
	assert_eq!(limit.unwrap(), CEILING);
	assert_eq!(
		message_limit_in_transaction(&s.runtime, seat)
			.await
			.unwrap(),
		CEILING
	);
	let path = format!("/api/executions/{}", seat.id);
	let (status, details) = common::get(&s.app, &s.token, &path).await;
	assert_eq!(status, 200, "{details}");
	assert_eq!(details["media_input_routes"], json!([]), "{details}");

	// The limit counts bytes: this has fewer characters than the ceiling.
	let too_long = format!("{}ab", "あ".repeat(CEILING / 3));
	assert_eq!(too_long.len(), CEILING + 1);
	let inputs = async || {
		aidash_server::database::test_root(async |outside| {
			s.runtime
				.store
				.run_inputs(outside, &TEST_FIXTURE, seat.id)
				.await
		})
		.await
		.unwrap()
		.len()
	};
	let before = inputs().await;
	let (status, refused) = common::post(
		&s.app,
		&s.token,
		&format!("{path}/message"),
		json!({"content": too_long, "idempotency_key": Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 400, "{refused}");
	assert_eq!(inputs().await, before);
}

/// How a person ends a standalone seat that still holds the hand-off.
#[derive(Clone, Copy, Debug)]
enum PersonEnds {
	/// They decline the sign-in of the seat's account.
	SignIn,
	/// The connection was lost after the prompt, and they give that turn up.
	UncertainTurn,
}

/// Such a seat holds team work, so the Card Writer ends its Run. The person's
/// decision is what ends the Task, and the prompt is not sent again.
#[rstest::rstest]
#[case::declined_sign_in(PersonEnds::SignIn, 0)]
#[case::reconciled_as_failed(PersonEnds::UncertainTurn, 1)]
#[tokio::test]
async fn a_person_ends_a_seat_that_holds_team_work(
	acp_host: Arc<Mutex<AcpHost>>,
	#[from(acp_runner)]
	#[with(acp_host.clone())]
	_runner: Arc<FakeRunner>,
	_runner_storage: Arc<tempfile::TempDir>,
	#[from(acp_runtime)]
	#[with(_runner.clone(), _runner_storage.clone())]
	_runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	fixture: common::ApplicationFixture,
	#[case] ends: PersonEnds,
	#[case] sent: usize,
) {
	const HAND_OFF: &str = "Item ID: report\nSummarize the latest findings.";
	if let PersonEnds::UncertainTurn = ends {
		let mut host = acp_host.lock().unwrap();
		host.signed_in.insert("claude_code".into());
		host.broken
			.insert("report".into(), VecDeque::from([Broken::Disconnected]));
	}
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	raise_scratch_limits(&scenario).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	register_and_approve_external_agent(
		&scenario.app,
		&scenario.token,
		&node,
		"claude-ext",
		"claude_code",
	)
	.await;
	let calls = request_topology(
		&scenario,
		&standalone_topology(),
		"Produce the requested report.",
		HAND_OFF,
	)
	.await;
	let mut plan = RouterPlan::new(&[], &[]);
	plan.conductor = VecDeque::from(calls);
	plan.conductor
		.extend((0..12).map(|_| say("The report is on its way.")));
	install_router(&scenario, Arc::new(Mutex::new(plan)));

	let asked = || async {
		match ends {
			PersonEnds::SignIn => open_sign_ins(&scenario).await.first().map(|(id, _)| *id),
			PersonEnds::UncertainTurn => open_confirmations(&scenario, RECONCILIATION_PROMPT_KIND)
				.await
				.first()
				.map(|(id, _)| *id),
		}
	};
	let operations = Operations::start(&scenario.runtime);
	drive_until(&scenario, &acp_host, "the seat asked a person", || async {
		asked().await.is_some()
	})
	.await;
	let seat: Uuid = query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("agent_id").eq("claude-ext"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(scenario.runtime.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	let run = || async {
		aidash_server::database::test_root(async |outside| {
			scenario
				.runtime
				.store
				.run(outside, &TEST_FIXTURE, seat)
				.await
		})
		.await
		.unwrap()
	};
	expect_seat_without_a_snapshot(&scenario, &run().await).await;

	let decision = match ends {
		PersonEnds::SignIn => json!({"done": false}),
		PersonEnds::UncertainTurn => json!("fail"),
	};
	answer(&scenario, asked().await.unwrap(), decision).await;
	drive_until(&scenario, &acp_host, "the seat's Run ended", || async {
		run().await.phase().is_terminal()
	})
	.await;
	operations.stop().await;

	let run = run().await;
	assert_eq!(run.phase(), RunPhase::Failed);
	assert_eq!(
		run.causes.ended_by(),
		Some(aidash_domain::run_state::TerminalKind::CouldNot),
		"the person's decision ended it, not a failure of the worker: {:?}",
		run.causes
	);
	let settled: i64 = query_scalar(
		&Query::select()
			.expr(Expr::cust("count(*)"))
			.from(Alias::new("events"))
			.and_where(Expr::col("kind").eq("execution.failed"))
			.and_where(Expr::cust_with_values(
				"data->>'run_id' = ? AND data->>'settled_by' = 'card_writer'",
				[Expr::value(seat.to_string())],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(scenario.runtime.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(settled, 1, "the Card Writer ended the seat's Run");
	assert_eq!(acp_host.lock().unwrap().queued_prompts("report"), sent);
}

/// #1938 through real workers. Every item meets one failure of its account:
///
/// - `p1` loses the connection after its prompt was sent. Only a person can say
///   what happens next, so it gives its slot up and asks once.
/// - `p2` finds the allowance used up. It waits for the reset and then completes,
///   while `p1` still waits for its answer.
/// - `n1` is rate limited. It waits in its own Run and uses up no attempt.
#[rstest::rstest]
#[tokio::test]
async fn queue_items_recover_from_a_disconnect_a_used_up_allowance_and_a_rate_limit(
	acp_host: Arc<Mutex<AcpHost>>,
	#[from(acp_runner)]
	#[with(acp_host.clone())]
	_runner: Arc<FakeRunner>,
	_runner_storage: Arc<tempfile::TempDir>,
	#[from(acp_runtime)]
	#[with(_runner.clone(), _runner_storage.clone())]
	_runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	fixture: common::ApplicationFixture,
) {
	{
		let mut host = acp_host.lock().unwrap();
		host.signed_in
			.extend(["claude_code".to_owned(), "codex".to_owned()]);
		for (item, broken) in [
			("p1", Broken::Disconnected),
			("p2", Broken::AllowanceExhausted),
			("n1", Broken::RateLimited),
		] {
			host.broken.insert(item.into(), VecDeque::from([broken]));
		}
	}
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	start_two_queues(&scenario).await;
	let operations = Operations::start(&scenario.runtime);
	let narrowest = std::cell::Cell::new(u64::MAX);
	drive_until(
		&scenario,
		&acp_host,
		"p2 and n1 completed while p1 waits for a person",
		|| async {
			let card = scenario.card().await;
			if !has_items(&card, PAGES_QUEUE, 2) || !has_items(&card, NOTES_QUEUE, 1) {
				return false;
			}
			let limit = queue_summary(&card, PAGES_QUEUE)["current_concurrency"]
				.as_u64()
				.unwrap();
			narrowest.set(narrowest.get().min(limit));
			item_record(&card, PAGES_QUEUE, "p1")["status"] == "needs_reconciliation"
				&& item_record(&card, PAGES_QUEUE, "p2")["status"] == "completed"
				&& item_record(&card, NOTES_QUEUE, "n1")["status"] == "completed"
		},
	)
	.await;
	let card = scenario.card().await;
	let pages = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(narrowest.get(), 1, "the failures halve two slots: {pages}");
	assert_eq!(pages["running"], 0, "p1 gave its slot up: {pages}");
	assert_eq!(pages["circuit_broken"], false, "{pages}");
	assert!(pages["profile_holds"].is_null(), "{pages}");
	assert_eq!(
		load_signals(&scenario).await,
		["disconnect", "response", "response", "throttle", "throttle"]
	);
	assert_eq!(item_record(&card, NOTES_QUEUE, "n1")["attempts"], 1);
	let (_, limited) = item_runs_and_tasks(&scenario, NOTES_QUEUE, "n1").await;
	assert_eq!(
		limited.len(),
		1,
		"the same Run came back after the back-off"
	);
	{
		let host = acp_host.lock().unwrap();
		for item in ["p1", "p2", "n1"] {
			assert_eq!(host.queued_prompts(item), 1, "{item}: {:?}", host.jobs);
		}
	}

	// The person lets p1 run again. It gets a slot back and completes.
	let asked = open_confirmations(&scenario, RECONCILIATION_PROMPT_KIND).await;
	assert_eq!(asked.len(), 1, "one question for one uncertain prompt");
	answer(&scenario, asked[0].0, json!("retry")).await;
	drive_until(
		&scenario,
		&acp_host,
		"p1 completed after the answer",
		|| async {
			item_record(&scenario.card().await, PAGES_QUEUE, "p1")["status"] == "completed"
		},
	)
	.await;
	operations.stop().await;
	let (_, runs) = item_runs_and_tasks(&scenario, PAGES_QUEUE, "p1").await;
	assert_eq!(runs.len(), 1, "the answer resumed the Run that asked");
	let host = acp_host.lock().unwrap();
	assert_eq!(
		host.queued_prompts("p1"),
		2,
		"one retry, as the person chose"
	);
	assert_eq!(
		(host.queued_prompts("p2"), host.queued_prompts("n1")),
		(1, 1)
	);
}

/// A person declines the one sign-in that both pages wait for. Both items end,
/// no prompt is sent, and the other account's queue does not notice.
#[rstest::rstest]
#[tokio::test]
async fn a_declined_sign_in_ends_every_item_that_waits_for_it(
	acp_host: Arc<Mutex<AcpHost>>,
	#[from(acp_runner)]
	#[with(acp_host.clone())]
	_runner: Arc<FakeRunner>,
	_runner_storage: Arc<tempfile::TempDir>,
	#[from(acp_runtime)]
	#[with(_runner.clone(), _runner_storage.clone())]
	_runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	fixture: common::ApplicationFixture,
) {
	acp_host.lock().unwrap().signed_in.insert("codex".into());
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	start_two_queues(&scenario).await;
	let operations = Operations::start(&scenario.runtime);
	drive_until(
		&scenario,
		&acp_host,
		"one page signs in and the other waits for it",
		|| async {
			let card = scenario.card().await;
			has_items(&card, PAGES_QUEUE, 2)
				&& queue_summary(&card, PAGES_QUEUE)["waiting_outage"] == 1
				&& open_sign_ins(&scenario).await.len() == 1
		},
	)
	.await;
	let (request, _) = open_sign_ins(&scenario).await[0];
	answer(&scenario, request, json!({"done": false})).await;
	drive_until(
		&scenario,
		&acp_host,
		"both pages ended and the note completed",
		|| async {
			let card = scenario.card().await;
			let failed = |item| item_record(&card, PAGES_QUEUE, item)["status"] == "failed";
			failed("p1")
				&& failed("p2")
				&& has_items(&card, NOTES_QUEUE, 1)
				&& item_record(&card, NOTES_QUEUE, "n1")["status"] == "completed"
		},
	)
	.await;
	operations.stop().await;
	let card = scenario.card().await;
	let pages = queue_summary(&card, PAGES_QUEUE);
	assert_eq!(pages["circuit_broken"], false, "{pages}");
	assert!(pages["profile_holds"].is_null(), "{pages}");
	assert!(open_sign_ins(&scenario).await.is_empty());
	let host = acp_host.lock().unwrap();
	assert_eq!(
		(host.queued_prompts("p1"), host.queued_prompts("p2")),
		(0, 0)
	);
	assert_eq!(host.of("authenticate").len(), 1, "nobody is asked again");
}

// ---------------------------------------------------------------------------
// The account's coordinator, without a Runner
// ---------------------------------------------------------------------------

fn account<'a>(s: &'a Scenario, subject: &str) -> ExternalAccount<'a> {
	ExternalAccount {
		f: &s.runtime,
		profile: AcpProfileKey::new("acme", subject, AcpHarness::ClaudeCode).unwrap(),
	}
}

/// A second live Run in the Tenant. Nothing steps either Run in these tests.
async fn another_run(s: &Scenario) -> Uuid {
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, opened) = common::post(
		&s.app,
		&s.token,
		"/api/threads",
		json!({"request": "Check another report.", "node": node,
			"task_model": {"model": {"id": "model", "version": "1.0.0"}}}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	let thread: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
	aidash_server::database::test_root(async |outside| {
		s.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.thread_id == thread)
	.unwrap()
	.id
}

async fn sweep(s: &Scenario, after: Span) {
	Box::pin(work_queue_evaluation_pass(&s.runtime, Utc::now() + after))
		.await
		.unwrap();
}

/// The sweep reads 64 due accounts at a time. The 65th must not wait forever.
#[rstest::rstest]
#[tokio::test]
async fn every_due_account_is_checked_however_many_are_due(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let s = Scenario::open(&fixture, false, vec![]).await;
	let subjects: Vec<String> = (0..65).map(|n| format!("person-{n}")).collect();
	for subject in &subjects {
		let account = account(&s, subject);
		let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
		assert_eq!(
			account.begin_sign_in(first, 1).await.unwrap(),
			SignInStart::Own
		);
		assert_eq!(
			account.begin_sign_in(second, 1).await.unwrap(),
			SignInStart::Busy
		);
	}
	// Every job is long past its limit, and nobody waits for these sign-ins.
	sweep(&s, Span::days(1)).await;
	for subject in &subjects {
		assert_eq!(
			account(&s, subject)
				.begin_sign_in(Uuid::new_v4(), 1)
				.await
				.unwrap(),
			SignInStart::Own,
			"{subject}'s abandoned sign-in still blocks the account"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn two_runs_share_one_sign_in_and_one_waiter_takes_it_over(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use ExternalAgentSeatHoldState::{Open, Released};
	let s = Scenario::open(&fixture, false, vec![]).await;
	let runs = [s.run, another_run(&s).await];
	let account = account(&s, "alice");
	let (owner, stranger) = (Uuid::new_v4(), Uuid::new_v4());
	assert_eq!(
		account.begin_sign_in(owner, 1).await.unwrap(),
		SignInStart::Own
	);
	let hold = account.wait_for_sign_in(runs[0], 1).await.unwrap().unwrap();
	let joined = account.wait_for_sign_in(runs[1], 1).await.unwrap().unwrap();
	assert_eq!(
		(hold.hold_id, hold.hold_generation),
		(joined.hold_id, joined.hold_generation)
	);

	// A job that does not own the sign-in cannot end it for the others.
	assert_eq!(
		account.begin_sign_in(stranger, 1).await.unwrap(),
		SignInStart::Busy
	);
	for end in [
		SignInEnd::Declined,
		SignInEnd::Expired,
		SignInEnd::Abandoned,
	] {
		account.sign_in_ended(stranger, end).await.unwrap();
	}
	sweep(&s, Span::zero()).await;
	for run in runs {
		assert_eq!(account.hold_state(run, &hold).await.unwrap(), Open);
	}

	// The owner is cancelled: exactly one waiter may try, the other keeps waiting.
	account
		.sign_in_ended(owner, SignInEnd::Abandoned)
		.await
		.unwrap();
	sweep(&s, Span::zero()).await;
	sweep(&s, Span::zero()).await;
	let states = [
		account.hold_state(runs[0], &hold).await.unwrap(),
		account.hold_state(runs[1], &hold).await.unwrap(),
	];
	let elected = runs[usize::from(states[0] != Released)];
	assert_eq!(
		states.iter().filter(|state| **state == Released).count(),
		1,
		"{states:?}"
	);
	assert!(states.contains(&Open), "{states:?}");

	// It is refused as well, joins the same hold and owns the next sign-in.
	let again = account.wait_for_sign_in(elected, 1).await.unwrap().unwrap();
	assert_eq!(again.hold_id, hold.hold_id);
	assert_eq!(account.hold_state(elected, &hold).await.unwrap(), Open);
	let next = Uuid::new_v4();
	assert_eq!(
		account.begin_sign_in(next, 1).await.unwrap(),
		SignInStart::Own
	);
	account
		.sign_in_ended(next, SignInEnd::SignedIn)
		.await
		.unwrap();
	for run in runs {
		assert_eq!(account.hold_state(run, &hold).await.unwrap(), Released);
	}

	// A refusal of the old credentials opens nothing any more.
	assert_eq!(
		account.begin_sign_in(Uuid::new_v4(), 1).await.unwrap(),
		SignInStart::Renewed
	);
	assert_eq!(account.wait_for_sign_in(runs[0], 1).await.unwrap(), None);
}

/// An unanswered sign-in keeps its waiters and asks a person how to go on. The
/// person's refusal then ends every wait.
#[rstest::rstest]
#[tokio::test]
async fn an_expired_sign_in_waits_for_a_person_and_a_decline_reaches_every_run(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let s = Scenario::open(&fixture, false, vec![]).await;
	let runs = [s.run, another_run(&s).await];
	let account = account(&s, "alice");
	let job = Uuid::new_v4();
	account.begin_sign_in(job, 1).await.unwrap();
	let hold = account.wait_for_sign_in(runs[0], 1).await.unwrap().unwrap();
	account.wait_for_sign_in(runs[1], 1).await.unwrap().unwrap();
	account
		.sign_in_ended(job, SignInEnd::Expired)
		.await
		.unwrap();
	sweep(&s, Span::zero()).await;
	sweep(&s, Span::zero()).await;
	for run in runs {
		assert_eq!(
			account.hold_state(run, &hold).await.unwrap(),
			ExternalAgentSeatHoldState::Open
		);
	}

	let sql = Query::select()
		.columns(["id", "prompt"].map(Alias::new))
		.from(Alias::new("human_requests"))
		.and_where(Expr::col("kind").eq("CONFIRMATION"))
		.and_where(Expr::col("response").is_null())
		.to_string(PostgresQueryBuilder);
	let asked = query(&sql)
		.fetch_all(s.runtime.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	assert_eq!(
		asked.len(),
		1,
		"one question for the account, not one per Run"
	);
	let prompt: String = asked[0].try_get("prompt").unwrap();
	let prompt: Value = serde_json::from_str(&prompt).unwrap();
	assert_eq!(prompt["kind"], "external_agent_profile_hold");
	assert_eq!(prompt["choices"], json!(["retry", "decline"]));
	let request: Uuid = asked[0].try_get("id").unwrap();
	let (status, answered) = common::post(
		&s.app,
		&s.token,
		&format!("/api/human-requests/{request}/answer"),
		json!("decline"),
	)
	.await;
	assert_eq!(status, 200, "{answered}");
	for run in runs {
		assert!(
			matches!(
				account.hold_state(run, &hold).await.unwrap(),
				ExternalAgentSeatHoldState::Declined { .. }
			),
			"the decline reaches {run}"
		);
	}
}

/// A key can be saved just before or just after a Run starts to wait for it. The
/// sweep finds it either way, also when the hint of the write is lost.
#[rstest::rstest]
#[tokio::test]
async fn a_key_saved_around_the_wait_releases_it(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use ExternalAgentSeatHoldState::{Open, Released};
	use aidash_application::tenant_secrets::{Put, Service};
	use aidash_server::apps::identity::repositories::{
		secret_store::PostgresStore, tenant_secrets::NativeRepository,
	};
	let s = Scenario::open(&fixture, false, vec![]).await;
	let (early, late) = (account(&s, "alice"), account(&s, "bob"));
	let waiting = early.wait_for_api_key(s.run, Uuid::new_v4()).await.unwrap();
	sweep(&s, Span::zero()).await;
	assert_eq!(early.hold_state(s.run, &waiting).await.unwrap(), Open);

	let pool = s.runtime.store.control_pool.clone();
	let store = Arc::new(
		aidash_server::database::test_root(async |outside| {
			PostgresStore::new(outside, pool.clone(), "33".repeat(32).into(), vec![]).await
		})
		.await
		.unwrap(),
	);
	aidash_server::database::test_root(async |outside| {
		Service {
			repository: Arc::new(NativeRepository { pool }),
			store: store.clone(),
			reader: Some(store),
			calls: None,
			fingerprint_key: Some("external-agent-account-at-least-32-bytes".into()),
			max_per_tenant: 64,
		}
		.put(
			outside,
			"acme",
			aidash_domain::external_agent::CLAUDE_API_KEY_SECRET,
			Put {
				expected_revision: 0,
				value: Some("external-agent-account-canary".into()),
				hosts: Some(vec!["api.anthropic.com".into()]),
			},
			"alice",
		)
		.await
	})
	.await
	.unwrap();

	let run = another_run(&s).await;
	let joined_after = late.wait_for_api_key(run, Uuid::new_v4()).await.unwrap();
	sweep(&s, Span::minutes(2)).await;
	assert_eq!(early.hold_state(s.run, &waiting).await.unwrap(), Released);
	assert_eq!(late.hold_state(run, &joined_after).await.unwrap(), Released);

	// The key did not help. The same version must not release the wait again and
	// again, and a person is asked instead.
	let refused = early.wait_for_api_key(s.run, Uuid::new_v4()).await.unwrap();
	sweep(&s, Span::minutes(4)).await;
	assert_eq!(early.hold_state(s.run, &refused).await.unwrap(), Open);
}

/// Two delegated Operations of one Run wait for the sign-in of another job, each
/// with its own subscription.
#[rstest::rstest]
#[tokio::test]
async fn delegated_operations_wait_for_one_sign_in_and_one_of_them_takes_it_over(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let s = Scenario::open(&fixture, false, vec![]).await;
	let account = account(&s, "alice");
	let owner = Uuid::new_v4();
	assert_eq!(
		account.begin_sign_in(owner, 1).await.unwrap(),
		SignInStart::Own
	);
	// Each waiter as `(operation, its own sign-in job)`.
	let waiters = [(); 2].map(|()| (Uuid::new_v4(), Uuid::new_v4()));
	let look = async || {
		let mut seen = Vec::new();
		for (operation, job) in waiters {
			seen.push(
				account
					.await_sign_in(s.run, operation, job, 1)
					.await
					.unwrap(),
			);
		}
		seen
	};
	assert_eq!(look().await, [SignInWait::Waiting, SignInWait::Waiting]);
	sweep(&s, Span::zero()).await;
	assert_eq!(look().await, [SignInWait::Waiting, SignInWait::Waiting]);

	// The owner is cancelled. The first waiter drives the sign-in from now on.
	account
		.sign_in_ended(owner, SignInEnd::Abandoned)
		.await
		.unwrap();
	sweep(&s, Span::zero()).await;
	assert_eq!(look().await, [SignInWait::Own, SignInWait::Waiting]);

	account
		.sign_in_ended(waiters[0].1, SignInEnd::Declined)
		.await
		.unwrap();
	let (operation, job) = waiters[1];
	assert_eq!(
		account
			.await_sign_in(s.run, operation, job, 1)
			.await
			.unwrap(),
		SignInWait::Declined
	);

	// Somebody asks again and signs in. A new Operation waits and then goes on.
	let (again, operation, job) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	assert_eq!(
		account.begin_sign_in(again, 1).await.unwrap(),
		SignInStart::Own
	);
	for (end, expected) in [
		(None, SignInWait::Waiting),
		(Some(SignInEnd::SignedIn), SignInWait::Renewed),
	] {
		if let Some(end) = end {
			account.sign_in_ended(again, end).await.unwrap();
		}
		assert_eq!(
			account
				.await_sign_in(s.run, operation, job, 1)
				.await
				.unwrap(),
			expected
		);
	}
}

/// Without a reset time one waiter tries the account. A delegation whose exchange is
/// over sends nothing when it goes on, so it never does that, and a person decides
/// when only such Runs are left.
#[rstest::rstest]
#[case::go_on("retry")]
#[case::give_up("decline")]
#[tokio::test]
async fn a_finished_delegation_shares_the_outage_but_never_tries_the_account(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] choice: &str,
) {
	let s = Scenario::open(&fixture, false, vec![]).await;
	let seat = another_run(&s).await;
	let delegations = [s.run, another_run(&s).await];
	let account = account(&s, "alice");
	let hold = account
		.wait_for_allowance(delegations[0], Uuid::new_v4(), true)
		.await
		.unwrap();
	account
		.wait_for_allowance(delegations[1], Uuid::new_v4(), true)
		.await
		.unwrap();
	let joined = account
		.wait_for_allowance(seat, Uuid::new_v4(), false)
		.await
		.unwrap();
	assert_eq!(joined.hold_id, hold.hold_id, "one outage for the account");
	sweep(&s, Span::minutes(6)).await;
	assert_eq!(
		account.hold_state(seat, &hold).await.unwrap(),
		ExternalAgentSeatHoldState::Released
	);
	// Only the delegations are left. No later probe lets one of them go on.
	for minutes in [20, 60] {
		sweep(&s, Span::minutes(minutes)).await;
		for run in delegations {
			assert_eq!(
				account.hold_state(run, &hold).await.unwrap(),
				ExternalAgentSeatHoldState::Open
			);
		}
	}
	let asked = open_confirmations(&s, HOLD_PROMPT_KIND).await;
	assert_eq!(asked.len(), 1);
	answer(&s, asked[0].0, json!(choice)).await;
	for run in delegations {
		let state = account.hold_state(run, &hold).await.unwrap();
		assert_eq!(
			matches!(state, ExternalAgentSeatHoldState::Released),
			choice == "retry",
			"{state:?}"
		);
		assert_ne!(state, ExternalAgentSeatHoldState::Open);
	}
}

/// A worker can stop after a refused Operation subscribed its Run. The Run finds
/// the hold by that Operation, also when a person declined it meanwhile.
#[rstest::rstest]
#[tokio::test]
async fn a_refused_operation_finds_its_hold_also_after_the_answer(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let s = Scenario::open(&fixture, false, vec![]).await;
	let account = account(&s, "alice");
	let operation = Uuid::new_v4();
	assert_eq!(
		account.seat_operation_hold(s.run, operation).await.unwrap(),
		None
	);
	let hold = account.wait_for_api_key(s.run, operation).await.unwrap();
	let expected = Some((hold.hold_id, hold.hold_generation));
	assert_eq!(
		account.seat_operation_hold(s.run, operation).await.unwrap(),
		expected
	);

	sweep(&s, Span::zero()).await;
	let asked = open_confirmations(&s, HOLD_PROMPT_KIND).await;
	assert_eq!(asked.len(), 1);
	answer(&s, asked[0].0, json!("decline")).await;
	assert_eq!(
		account.seat_operation_hold(s.run, operation).await.unwrap(),
		expected
	);
	assert!(matches!(
		account.hold_state(s.run, &hold).await.unwrap(),
		ExternalAgentSeatHoldState::Declined { .. }
	));
}

/// A seat of a Work Queue learns that another job signs in, and its Card Writer
/// takes the wait over later. An answer in between must not be asked for again.
#[rstest::rstest]
#[case::declined(Some(SignInEnd::Declined))]
#[case::signed_in(Some(SignInEnd::SignedIn))]
#[case::still_open(None)]
#[tokio::test]
async fn an_answer_before_the_card_writer_takes_over_is_not_lost(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] end: Option<SignInEnd>,
) {
	use aidash_domain::external_agent::ProfileHoldResolution::{Declined, Released};
	let s = Scenario::open(&fixture, false, vec![]).await;
	let account = account(&s, "alice");
	let owner = Uuid::new_v4();
	account.begin_sign_in(owner, 1).await.unwrap();
	assert_eq!(
		account.begin_sign_in(Uuid::new_v4(), 1).await.unwrap(),
		SignInStart::Busy
	);
	account.seat_waits(s.run, Uuid::new_v4()).await.unwrap();
	if let Some(end) = end {
		account.sign_in_ended(owner, end).await.unwrap();
	}
	let answer = account.take_seat_sign_in(s.run).await.unwrap();
	assert!(
		match end {
			Some(SignInEnd::Declined) => matches!(answer, Some(Declined { .. })),
			Some(_) => matches!(answer, Some(Released { .. })),
			None => answer.is_none(),
		},
		"{answer:?}"
	);
	// The item has the wait now, and the Run's own is over.
	assert_eq!(account.take_seat_sign_in(s.run).await.unwrap(), None);
}

/// Items wait on their Card, so ending the hold gives the Card Writer work. A hold
/// whose last item was cancelled ends without asking anybody.
#[rstest::rstest]
#[tokio::test]
async fn an_item_that_waits_calls_the_card_writer_and_a_cancelled_one_frees_the_account(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let s = Scenario::open(&fixture, false, vec![]).await;
	let carol = account(&s, "carol");
	let job = Uuid::new_v4();
	carol.begin_sign_in(job, 1).await.unwrap();
	carol.wait_for_sign_in(s.run, 1).await.unwrap().unwrap();
	carol.sign_in_ended(job, SignInEnd::Expired).await.unwrap();
	sweep(&s, Span::zero()).await;
	let asked = open_confirmations(&s, HOLD_PROMPT_KIND).await;
	assert_eq!(asked.len(), 1);
	// A person's refusal reaches the item that waits as well, and calls the Card
	// Writer as soon as it is saved.
	carol.item_waits(s.thread, "p2", true).await.unwrap();
	ExternalAccount::card_writer_was_called().await;
	answer(&s, asked[0].0, json!("decline")).await;
	assert!(ExternalAccount::card_writer_was_called().await);

	let job = Uuid::new_v4();
	carol.begin_sign_in(job, 1).await.unwrap();
	carol.item_waits(s.thread, "p2", true).await.unwrap();
	carol.sign_in_ended(job, SignInEnd::Expired).await.unwrap();
	carol.item_waits(s.thread, "p2", false).await.unwrap();
	sweep(&s, Span::minutes(1)).await;
	assert!(open_confirmations(&s, HOLD_PROMPT_KIND).await.is_empty());
	let row = Query::select()
		.column(Alias::new("due_at"))
		.from(Alias::new("external_agent_profiles"))
		.and_where(Expr::col("scope_key").eq(carol.profile.scope_key()))
		.and_where(Expr::col("due_at").is_not_null())
		.to_string(PostgresQueryBuilder);
	assert!(
		query(&row)
			.fetch_all(s.runtime.store.pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap()
			.is_empty(),
		"the account still has an open hold"
	);

	for (subject, waits) in [("alice", true), ("bob", false)] {
		let account = account(&s, subject);
		let job = Uuid::new_v4();
		account.begin_sign_in(job, 1).await.unwrap();
		if waits {
			account.item_waits(s.thread, "p1", true).await.unwrap();
		}
		assert_eq!(
			account
				.sign_in_ended(job, SignInEnd::Declined)
				.await
				.unwrap(),
			waits,
			"{subject}"
		);
	}
}
