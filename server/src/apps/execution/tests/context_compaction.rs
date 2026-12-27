//! Provider-driven compaction on long Runs against an msw model provider: arrival
//! offload, the ~70% batch, the Summary Stage on the Agent's own model, repeated
//! Journal reads, provider overflow recovery and reported usage
//! (ADR 0010-staged, 0125, 0245).
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "support/fixtures.rs"]
mod common;

use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::{RunControl, context::recovery::Failure};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	context::ContextEvent,
	domain::{Run, RunPhase},
	federation::Federation,
	harness::Harness,
};
use common::{RuntimeFixture, TestApplication};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, RecordedRequest, rest};
use serde_json::{Value, json};
use std::{
	collections::VecDeque,
	sync::{Arc, Mutex},
};
use uuid::Uuid;

#[path = "support/tenant_openrouter.rs"]
mod tenant_openrouter;

#[path = "context_compaction/estimates.rs"]
mod estimates;
#[path = "context_compaction/offload.rs"]
mod offload;
#[path = "context_compaction/overflow.rs"]
mod overflow;
#[path = "context_compaction/summary.rs"]
mod summary;

/// The Agent version every scenario runs, pinned to the small model.
const AGENT_VERSION: &str = "1.0.1";
/// The small model's window, so a few tool results cross every threshold.
const WINDOW: usize = 48_000;

/// One scripted provider answer to an Agent inference.
enum Reply {
	/// An assistant message with the provider-reported prompt tokens.
	Message { message: Value, prompt_tokens: u64 },
	/// A non-2xx answer, such as a context-length rejection.
	Status { status: u16, body: Value },
	/// A 429 rate-limit response with a long `Retry-After` header.
	Limited,
	/// A complete 200 body, such as a truncated completion.
	Raw(Value),
}

/// A Node whose research Agent runs on a small-window model served by msw. The
/// same worker serves the HTTP Tool (`/effect`) the Agent binds.
struct LongRun {
	_runtime: RuntimeFixture,
	f: Federation,
	app: TestApplication,
	token: String,
	task: Uuid,
	url: String,
	schema: String,
	provider: MockServiceWorker,
	replies: Arc<Mutex<VecDeque<Reply>>>,
	tool_results: Arc<Mutex<VecDeque<Value>>>,
	summaries: Arc<Mutex<VecDeque<Value>>>,
	/// Refusals the next Summary Stage requests get before any summary.
	summary_refusals: Arc<Mutex<VecDeque<(u16, Value)>>>,
}

impl LongRun {
	/// `model` overrides fields of the small model's definition.
	async fn new(runtime: RuntimeFixture, model: Value) -> Self {
		Self::with_provider(runtime, model, false).await
	}

	/// The same Node whose small model is an OpenRouter route reached through
	/// the Tenant's Provider Credential, which the fake issuer points at msw.
	async fn openrouter(runtime: RuntimeFixture) -> Self {
		Self::with_provider(runtime, json!({}), true).await
	}

	async fn with_provider(runtime: RuntimeFixture, model: Value, openrouter: bool) -> Self {
		Self::with_agent(runtime, model, openrouter, |_| {}).await
	}

	async fn with_agent(
		runtime: RuntimeFixture,
		model: Value,
		openrouter: bool,
		configure: impl FnOnce(&mut Value),
	) -> Self {
		let (mut f, url, schema) = runtime.parts();
		let credentials = openrouter.then(|| tenant_openrouter::install(&mut f));
		let provider = MockServiceWorker::new();
		let replies = Arc::new(Mutex::new(VecDeque::<Reply>::new()));
		let tool_results = Arc::new(Mutex::new(VecDeque::<Value>::new()));
		let summaries = Arc::new(Mutex::new(VecDeque::<Value>::new()));
		let summary_refusals = Arc::new(Mutex::new(VecDeque::<(u16, Value)>::new()));
		let script = replies.clone();
		let summary_script = summaries.clone();
		let refusal_script = summary_refusals.clone();
		provider.handle(
			rest::post("/v1/chat/completions").respond_with(move |request| {
				let body: Value = request.body_json().unwrap();
				if is_summary(&body) {
					if let Some((status, body)) = refusal_script.lock().unwrap().pop_front() {
						return MockResponse::json(body).with_status(status);
					}
					let summary = summary_script.lock().unwrap().pop_front().unwrap_or_else(
						|| json!({"retained":previous_item_ids(&body),"labels":[],"prose":"Continue the task."}),
					);
					return completion(
						json!({"role":"assistant","content":summary.to_string()}),
						50,
					);
				}
				match script.lock().unwrap().pop_front() {
					Some(Reply::Message {
						message,
						prompt_tokens,
					}) => completion(message, prompt_tokens),
					Some(Reply::Status { status, body }) => {
						MockResponse::json(body).with_status(status)
					}
					Some(Reply::Limited) => {
						MockResponse::json(json!({"error":{"message":"rate limited"}}))
							.with_status(429)
							.with_header("retry-after", "600")
					}
					Some(Reply::Raw(body)) => MockResponse::json(body),
					None => completion(json!({"role":"assistant","content":"Done"}), 1),
				}
			}),
		);
		let results = tool_results.clone();
		provider.handle(rest::post("/effect").respond_with(move |_| {
			MockResponse::json(
				results
					.lock()
					.unwrap()
					.pop_front()
					.unwrap_or(json!({"ok":true})),
			)
		}));
		provider.start().await;
		let endpoint = provider.url();
		let app = common::application(f.clone()).await;
		let (mut policy, token, task) = common::bootstrap(&f, &app, &endpoint).await;
		let mut config = json!({"provider":"openai_compatible","model_id":"fixture-small",
			"endpoint":format!("{endpoint}/v1"),"context_window":WINDOW,"provider_max_output_tokens":1024,
			"modalities":["text"],"cost":{},"streaming":false});
		if let Some(credentials) = &credentials {
			credentials.connect("acme").await;
			*credentials.endpoint.lock().unwrap() = format!("{endpoint}/v1");
			config["provider"] = json!("openrouter");
			config["model_id"] = json!("vendor/fixture-small");
			config["endpoint"] = json!("https://openrouter.ai/api/v1");
			config["provider_credential"] = json!("openrouter");
		}
		for (key, value) in model.as_object().unwrap() {
			config[key] = value.clone();
		}
		let entry = json!({"id":"small","version":"1.0.0","kind":"model","name":{"en":"small"},
			"description":{"en":"fixture"},"capabilities":[],"languages":["en"],
			"schema":{"type":"object"},"config":config});
		let (status, body) = common::post(&app, &token, "/api/registry", entry).await;
		assert_eq!(status, 200, "{body}");
		let node = aidash_domain::nodes::NodeName::derived("acme");
		let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog",
			json!({"node":node,"entry":{"id":"small","version":"1.0.0"},"expected_revision":0,"enabled":true})).await;
		assert_eq!(status, 200, "{body}");
		let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
		let mut agent = aidash_server::database::test_root(async |outside| {
			f.registry.get(outside, &tenant, "research", "1.0.0").await
		})
		.await
		.unwrap();
		agent.version = AGENT_VERSION.into();
		agent.binding_normalization = None;
		agent.config["model"] = json!({"id":"small","version":"1.0.0"});
		agent.config["remove_default"] = json!(aidash_domain::registry::bindings::DEFAULT_TOOLS);
		configure(&mut agent.config);
		let (status, body) = common::post(&app, &token, "/api/registry", json!(agent)).await;
		assert_eq!(status, 200, "{body}");
		let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog",
			json!({"node":node,"entry":{"id":"research","version":AGENT_VERSION},"expected_revision":0,"enabled":true})).await;
		assert_eq!(status, 200, "{body}");
		policy["subjects"][aidash_server::domain::qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
			"research",
			AGENT_VERSION,
		)] = json!({"kind":"agent","node":node});
		common::replace_policy(&f.store, "acme", policy).await;
		Self {
			_runtime: runtime,
			f,
			app,
			token,
			task,
			url,
			schema,
			provider,
			replies,
			tool_results,
			summaries,
			summary_refusals,
		}
	}

	async fn close(self) {
		self.provider.stop().await;
		common::cleanup(self.f, &self.url, &self.schema).await;
	}

	/// Admit the fixture task to the small-model Agent and return its Run.
	async fn delegate(&self) -> Run {
		let (status, body) = common::post(
			&self.app,
			&self.token,
			&format!("/api/tasks/{}/delegate", self.task),
			json!({"node_id":self.f.config.deployment,"agent":{"id":"research","version":AGENT_VERSION}}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		aidash_server::database::test_root(async |outside| {
			self.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == self.task)
		.unwrap()
	}

	/// Queue an assistant turn that calls `name` with `arguments`, optionally
	/// with assistant text beside the call.
	fn call(&self, id: &str, name: &str, arguments: Value, text: Option<&str>) {
		self.reply(
			json!({"role":"assistant","content":text,"tool_calls":[{"id":id,"type":"function",
				"function":{"name":name,"arguments":arguments.to_string()}}]}),
			1,
		);
	}

	fn reply(&self, message: Value, prompt_tokens: u64) {
		self.replies.lock().unwrap().push_back(Reply::Message {
			message,
			prompt_tokens,
		});
	}

	fn reject(&self, status: u16, body: Value) {
		self.replies
			.lock()
			.unwrap()
			.push_back(Reply::Status { status, body });
	}

	fn raw(&self, body: Value) {
		self.replies.lock().unwrap().push_back(Reply::Raw(body));
	}

	fn tool_result(&self, result: Value) {
		self.tool_results.lock().unwrap().push_back(result);
	}

	/// Every Agent inference the provider received, in order, without summaries.
	fn inferences(&self) -> Vec<Value> {
		self.model_calls()
			.into_iter()
			.filter(|body| !is_summary(body))
			.collect()
	}

	/// Every Summary Stage request the provider received.
	fn summary_calls(&self) -> Vec<Value> {
		self.model_calls().into_iter().filter(is_summary).collect()
	}

	fn model_calls(&self) -> Vec<Value> {
		self.provider
			.calls_to("/v1/chat/completions")
			.all()
			.iter()
			.map(|call: &RecordedRequest| call.body_json().unwrap())
			.collect()
	}

	fn effects(&self) -> usize {
		self.provider.calls_to("/effect").count()
	}

	async fn run(&self, id: Uuid) -> Run {
		aidash_server::database::test_root(async |outside| {
			self.f.store.run(outside, &TEST_FIXTURE, id).await
		})
		.await
		.unwrap()
	}

	/// Step the Run with a real worker until `done` holds, at most `limit` steps.
	async fn step_until(&self, id: Uuid, limit: usize, done: impl Fn(&Run) -> bool) -> Run {
		let worker = Harness {
			federation: self.f.clone(),
		};
		for _ in 0..limit {
			let run = self.run(id).await;
			if done(&run) {
				return run;
			}
			assert!(
				run.control == RunControl::Active
					&& !matches!(
						run.phase(),
						RunPhase::Completed | RunPhase::Failed | RunPhase::Cancelled
					),
				"run stopped early: phase={} control={:?} state={:?} error={:?}",
				run.phase(),
				run.control,
				run.state,
				run.causes
			);
			worker.worker_once().await.unwrap();
		}
		let run = self.run(id).await;
		assert!(
			done(&run),
			"condition never held: phase={} state={:?}",
			run.phase(),
			run.state
		);
		run
	}

	/// Step the Run to completion.
	async fn complete(&self, id: Uuid) -> Run {
		self.step_until(id, 64, |run| run.phase() == RunPhase::Completed)
			.await
	}

	async fn context_paused(&self, id: Uuid, expected: Failure) -> Run {
		let run = self
			.step_until(id, 64, |run| run.control == RunControl::Paused)
			.await;
		assert_eq!(
			run.recovery.context_reason,
			Some(expected),
			"{:?}",
			run.causes
		);
		run
	}

	/// Names of the events recorded for one Run, in order.
	async fn events(&self, run: Uuid) -> Vec<String> {
		test_root(async |outside| {
			self.f
				.store
				.events(outside, &TEST_FIXTURE, 0, None, 10_000)
				.await
		})
		.await
		.unwrap()
		.into_iter()
		.filter(|event| event.data["run_id"] == json!(run.to_string()))
		.map(|event| event.kind)
		.collect()
	}

	/// The authoritative Context Journal of one Run.
	async fn journal(&self, run: Uuid) -> Vec<(i64, Value)> {
		sqlx::query_as::<_, (i64, Value)>(
			"SELECT seq, event FROM run_context_events WHERE run_id = $1 ORDER BY seq",
		)
		.bind(run)
		.fetch_all(self.f.store.pool.fixture_driver())
		.await
		.unwrap()
	}

	/// Usage Records of one Run, in dispatch order.
	async fn usage(&self, run: Uuid) -> Vec<Usage> {
		sqlx::query_as::<_, Usage>(
			"SELECT purpose, estimated_tokens, outcome, rejection_class, model_id, calibration_sample \
			 FROM inference_usage WHERE run_id = $1 ORDER BY created_at, attempt_id",
		)
		.bind(run)
		.fetch_all(self.f.store.pool.fixture_driver())
		.await
		.unwrap()
	}
}

#[derive(Debug, sqlx::FromRow)]
struct Usage {
	purpose: String,
	estimated_tokens: Option<i64>,
	outcome: String,
	rejection_class: Option<String>,
	model_id: String,
	calibration_sample: Option<bool>,
}

/// Summary Stage requests, whether standalone or a Native continuation, are
/// the only model requests that ask for structured output.
fn is_summary(body: &Value) -> bool {
	body.get("response_format")
		.is_some_and(|format| !format.is_null())
}

/// The `previous_item_ids` a summary request asks the summarizer to retain.
fn previous_item_ids(body: &Value) -> Value {
	const KEY: &str = "\"previous_item_ids\":";
	for message in body["messages"].as_array().into_iter().flatten() {
		let texts: Vec<&str> = match &message["content"] {
			Value::String(text) => vec![text.as_str()],
			Value::Array(parts) => parts
				.iter()
				.filter_map(|part| part["text"].as_str())
				.collect(),
			_ => vec![],
		};
		for text in texts {
			if let Some(index) = text.rfind(KEY)
				&& let Some(Ok(ids)) =
					serde_json::Deserializer::from_str(&text[index + KEY.len()..])
						.into_iter::<Value>()
						.next()
			{
				return ids;
			}
		}
	}
	json!([])
}

fn completion(message: Value, prompt_tokens: u64) -> MockResponse {
	let finish = if message.get("tool_calls").is_some() {
		"tool_calls"
	} else {
		"stop"
	};
	MockResponse::json(
		json!({"choices":[{"index":0,"finish_reason":finish,"message":message}],
		"usage":{"prompt_tokens":prompt_tokens,"completion_tokens":1}}),
	)
}

/// The provider's context-length rejection, worded as OpenRouter relays it.
fn overflow_body() -> Value {
	json!({"error":{"code":400,"message":"This endpoint's maximum context length is 48000 tokens. However, you requested about 60000 tokens."}})
}

/// A tool result of about `bytes` bytes whose text names `label`.
fn large(label: &str, bytes: usize) -> Value {
	json!({"label":label,"body":format!("{label} ").repeat(bytes / (label.len() + 1))})
}

/// The tool results of one Run's projection, by call id.
fn tool_results(run: &Run) -> Vec<(String, Value)> {
	run.context
		.events()
		.filter_map(|event| match event {
			ContextEvent::Tool { call, result, .. } => {
				Some((call.id.clone(), common::tool_receipt(result)))
			}
			_ => None,
		})
		.collect()
}

/// The `tool` messages of a Chat request, parsed, by call id.
fn wire_tool_results(body: &Value) -> Vec<(String, String)> {
	body["messages"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|message| message["role"] == "tool")
		.map(|message| {
			let content = match &message["content"] {
				Value::String(text) => text.clone(),
				Value::Array(parts) => parts
					.iter()
					.filter_map(|part| part["text"].as_str())
					.collect::<String>(),
				other => other.to_string(),
			};
			(
				message["tool_call_id"]
					.as_str()
					.unwrap_or_default()
					.to_owned(),
				content,
			)
		})
		.collect()
}

#[rstest::rstest]
#[tokio::test]
async fn zero_retries_pauses_the_child_and_wakes_its_waiting_parent_once_across_restart(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	use aidash_domain::run_state::ContextRetryResolver;
	use tokio::time::{Duration, sleep, timeout};

	let mut l = LongRun::with_agent(runtime, json!({}), false, |config| {
		config["remove_default"]
			.as_array_mut()
			.unwrap()
			.retain(|tool| tool != "task_create" && tool != "task_wait");
	})
	.await;
	let parent = l.delegate().await;
	l.call(
		"create",
		"task_create",
		json!({"title":"Read evidence","description":"Read the supplied evidence","requirements":{}}),
		None,
	);
	l.call("watch", "task_wait", json!({"seconds":300}), None);
	let waiting = l
		.step_until(parent.id, 16, |run| run.phase() == RunPhase::Waiting)
		.await;
	let (_, created) = tool_results(&waiting)
		.into_iter()
		.find(|(id, _)| id == "create")
		.unwrap();
	l.task = serde_json::from_value(created["id"].clone()).unwrap();
	let child = l.delegate().await;

	// This rejection still has reducible history. A legacy zero limit
	// forbids even the first retry, including any Summary call.
	l.call("reducible", "plugin_0", json!({}), None);
	l.tool_result(large("evidence", 9000));
	l.reject(400, overflow_body());
	// The public registry no longer accepts legacy Agent policies. Restore
	// the persisted zero-retry episode at the worker replacement boundary.
	let rejected = l
		.step_until(child.id, 16, |run| !run.context.recovery.is_initial())
		.await;
	assert_eq!(rejected.context.recovery.rejected.len(), 1);
	{
		use aidash_server::database::lock_order::{self, LockKey, LockMode, LockResource};
		use reinhardt::query::{Alias, Expr, ExprTrait as _};
		let mut tx = l.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let changed = lock_order::execute_update_for_mode(
			&mut *tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(child.id)],
			LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						Alias::new("context"),
						common::fixture_json_set(
							Expr::col("context").into(),
							&["recovery", "retry_limit"],
							json!(0),
						),
					)
					.and_where(Expr::col("id").eq(Expr::value(child.id)))
					.and_where(Expr::col("revision").eq(Expr::value(rejected.revision)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(changed, 1);
	}
	let calls_before_resume = l.model_calls().len();
	let paused = l
		.context_paused(child.id, Failure::ContextRetryExhausted)
		.await;
	assert_eq!(l.model_calls().len(), calls_before_resume);
	assert_eq!(calls_before_resume, 4);
	assert!(l.summary_calls().is_empty());
	assert_eq!(l.effects(), 1);
	let detail = paused.recovery.context_retry_intervention.as_ref().unwrap();
	assert_eq!(detail.resolver, ContextRetryResolver::AuthorizedResume);
	assert_eq!(detail.rejection_class, "context_overflow");
	assert_eq!(detail.attempts_used, 1);
	assert_eq!(detail.retry_limit, 0);
	assert_eq!(paused.context.recovery.rejected.len(), 1);

	// A replacement worker has only the committed activation and wait
	// cursor to go on. Let the coalesced wake become due.
	l.call("watch_again", "task_wait", json!({"seconds":300}), None);
	let worker = Harness {
		federation: l.f.clone(),
	};
	timeout(Duration::from_secs(10), async {
		while !worker.worker_once().await.unwrap() {
			sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("the child pause must wake the waiting parent");
	let again = l
		.step_until(parent.id, 16, |run| {
			run.phase() == RunPhase::Waiting
				&& run.recovery.thread_event_cursor != waiting.recovery.thread_event_cursor
		})
		.await;
	let (_, notice) = tool_results(&again)
		.into_iter()
		.find(|(id, _)| id == "watch")
		.unwrap();
	assert_eq!(notice["changes"].as_array().unwrap().len(), 1);
	assert_eq!(notice["changes"][0]["task_id"], json!(child.task_id));
	assert_eq!(notice["changes"][0]["status"], "context_retry_exhausted");
	assert!(notice["changes"][0]["completion_message_id"].is_null());
	assert_eq!(l.model_calls().len(), 5);
	assert!(
		l.inferences()
			.last()
			.unwrap()
			.to_string()
			.contains("context_retry_exhausted")
	);

	// Another restart must leave both the ordinary wait and the pause intact.
	let restarted = Harness {
		federation: l.f.clone(),
	};
	assert!(!restarted.worker_once().await.unwrap());
	assert_eq!(l.model_calls().len(), 5);
	assert_eq!(l.run(child.id).await.control, RunControl::Paused);
	let notices: Vec<_> = test_root(async |outside| {
		l.f.store
			.events(outside, &TEST_FIXTURE, 0, None, 10_000)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.filter(|event| {
		event.kind == "execution.context_blocked" && event.data["run_id"] == json!(child.id)
	})
	.collect();
	assert_eq!(notices.len(), 1);
	assert_eq!(
		notices[0].data["intervention"],
		json!({
			"id":detail.id,
			"kind":"context_retry_exhausted",
			"origin":"system",
			"eligible_resolvers":["authorized_resume"]
		})
	);

	let (status, result) = common::post(
		&l.app,
		&l.token,
		&format!("/api/executions/{}/control", child.id),
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	let resumed = l.run(child.id).await;
	assert_eq!(resumed.control, RunControl::Active);
	assert!(resumed.recovery.context_retry_intervention.is_none());
	assert_eq!(resumed.context.recovery, paused.context.recovery);
	l.close().await;
}
