//! Tool Batches: atomic batch admission in the invocation journal, the
//! registry contract for batching settings, and model-driven batches of real
//! core file reads.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "support/fixtures.rs"]
mod common;
use aidash_application::ports::execution::ToolSlots;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::{
	Error,
	capabilities::{Profile, Runtime},
	context::ContextEvent,
	domain::{Run, RunPhase, RunState},
	federation::Federation,
	harness::Harness,
	store::{Invocation, Store},
};
use common::{
	RuntimeFixture, TestApplication,
	upstream_fixtures::{self, reply},
};
use reinhardt::ServerRouter as Router;
use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
use reinhardt::test::fixtures::server::TestServerGuard;
use serde_json::{Value, json};
use std::{
	collections::VecDeque,
	sync::{Arc, Mutex},
	time::{Duration, Instant},
};
use uuid::Uuid;

async fn contract_accepts(
	pool: &sqlx::PgPool,
	function: &str,
	values: Vec<serde_json::Value>,
) -> bool {
	use reinhardt::query::{
		Alias, Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let query = Query::select()
		.expr(reinhardt::query::SimpleExpr::FunctionCall(
			Alias::new(function).into_iden(),
			values
				.into_iter()
				.map(|v| match v {
					serde_json::Value::String(text) => Expr::value(text).into(),
					value => Expr::value(value).into(),
				})
				.collect(),
		))
		.to_string(PostgresQueryBuilder);
	sqlx::query_scalar(&query).fetch_one(pool).await.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn registry_contract_bounds_tool_parallelism_and_concurrency_narrowing(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
) {
	// Arrange: a minimal valid Agent definition binding one Tool.
	let (f, url, schema) = runtime.parts();
	let pool = f.store.pool.fixture_driver().clone();
	let agent = |parallelism: Option<Value>, narrow: Value| {
		let mut config = json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Test",
			"bindings":[{"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"http","version":"1.0.0"},"alias":"plugin_0","narrow":narrow}]});
		if let Some(parallelism) = parallelism {
			config["tool_parallelism"] = parallelism;
		}
		vec![config]
	};
	let accepts =
		async |config| contract_accepts(&pool, "aidash_agent_bindings_is_valid", config).await;
	// Act / Assert: an Agent no longer sets its own Tool Parallelism (#1019);
	// the Node's Tool Slots bound it, so any value of the field is refused.
	assert!(accepts(agent(None, json!({}))).await);
	for retired in [json!(1), json!(64), json!(0), json!("2"), Value::Null] {
		assert!(
			!accepts(agent(Some(retired.clone()), json!({}))).await,
			"{retired}"
		);
	}
	for valid in ["sequential", "shared_read"] {
		assert!(
			accepts(agent(None, json!({"concurrency":valid}))).await,
			"{valid}"
		);
	}
	for invalid in [json!("parallel"), json!(1), json!(["sequential"])] {
		assert!(
			!accepts(agent(None, json!({"concurrency":invalid.clone()}))).await,
			"{invalid}"
		);
	}
	// Only Tool and Bundle Bindings bind Tools whose concurrency can be lowered.
	let binding = |kind: &str, narrow: Value| {
		let mut config = agent(None, json!({})).remove(0);
		config["bindings"] = json!([{"kind":kind,"target":{"registry_deployment":f.config.deployment,"id":kind,"version":"1.0.0"},"narrow":narrow}]);
		vec![config]
	};
	for kind in ["tool", "bundle"] {
		assert!(
			accepts(binding(kind, json!({"concurrency":"sequential"}))).await,
			"{kind}"
		);
	}
	for kind in ["skill", "source"] {
		assert!(accepts(binding(kind, json!({}))).await, "{kind}");
		assert!(
			!accepts(binding(kind, json!({"concurrency":"sequential"}))).await,
			"{kind}"
		);
	}
	// A descriptor may restate shared_read only for a provider that declares it.
	let descriptor = |operation: &str, provider: &str, tier: &str, claim: &str| {
		vec![
			json!({"registry_deployment":f.config.deployment,"provider":provider,"operation":operation,
			"default_alias":operation,"tier":tier,"narrow":{"concurrency":claim}}),
		]
	};
	let describes =
		async |config| contract_accepts(&pool, "aidash_descriptor_is_valid", config).await;
	for claim in ["sequential", "shared_read"] {
		assert!(
			describes(descriptor("file_read", "core.files@1", "builtin", claim)).await,
			"{claim}"
		);
	}
	assert!(
		describes(descriptor(
			"apply_patch",
			"core.files@1",
			"sandboxed",
			"sequential"
		))
		.await
	);
	assert!(
		!describes(descriptor(
			"apply_patch",
			"core.files@1",
			"sandboxed",
			"shared_read"
		))
		.await
	);
	// The Agent Browser's built-in tools (registry 0095, ADR 0163) are admitted as seeded,
	// and only the pinned operations are.
	for operation in aidash_domain::browser::FORWARDED_TOOLS
		.iter()
		.chain([&aidash_domain::browser::HANDOVER_TOOL])
	{
		let seeded = aidash_domain::tool::providers::core_descriptor(
			f.config.deployment.as_str(),
			operation,
		)
		.unwrap();
		assert!(
			describes(vec![serde_json::to_value(seeded).unwrap()]).await,
			"{operation}"
		);
	}
	assert!(
		!describes(descriptor(
			"browser_evaluate",
			"core.browser@1",
			"sandboxed",
			"sequential"
		))
		.await
	);
	common::cleanup(f, &url, &schema).await;
}

type Responses = Arc<Mutex<VecDeque<Value>>>;
type Requests = Arc<Mutex<Vec<Value>>>;

/// Holds back a scripted answer marked `"hold": true` until the test
/// releases it, so a test can look at the database while the call is open.
#[derive(Default)]
struct ModelGate {
	entered: tokio::sync::Notify,
	release: tokio::sync::Notify,
}
type Gate = Arc<ModelGate>;

#[rstest::fixture]
fn model_gate() -> Gate {
	Arc::default()
}

#[rstest::fixture]
fn scripted_responses() -> Responses {
	Arc::new(Mutex::new(VecDeque::new()))
}

#[rstest::fixture]
fn captured_requests() -> Requests {
	Arc::new(Mutex::new(Vec::new()))
}

/// A local model that replays scripted responses and otherwise stops.
#[rstest::fixture]
fn scripted_model_router(
	scripted_responses: Responses,
	captured_requests: Requests,
	model_gate: Gate,
) -> Arc<Router> {
	Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/v1/chat/completions",
				http::Method::POST,
				reply(move |request: reinhardt::Request| {
					let body = request.json::<Value>().unwrap();
					let input = body.to_string();
					captured_requests.lock().unwrap().push(body);
					let mut message = {
						let mut responses = scripted_responses.lock().unwrap();
						let next = responses.iter().position(|response| {
							response["when_request_contains"].as_array().is_none_or(|terms| {
								terms.iter().all(|term| input.contains(term.as_str().unwrap()))
							})
						});
						next.and_then(|index| responses.remove(index))
							.map(|mut response| {
								response.as_object_mut().unwrap().remove("when_request_contains");
								response
							})
							.unwrap_or_else(|| json!({"role":"assistant","content":"Done"}))
					};
					let hold = message.as_object_mut().unwrap().remove("hold").is_some();
					let gate = model_gate.clone();
					let finish = if message.get("tool_calls").is_some() {
						"tool_calls"
					} else {
						"stop"
					};
					async move {
						if hold {
							gate.entered.notify_one();
							gate.release.notified().await;
						}
						reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":finish,"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
					}
				}),
			)
			.route(
				"/v1/embeddings",
				http::Method::POST,
				reply(|_: reinhardt::Request| async {
					reinhardt::Response::ok().with_json(&json!({
						"model":"fixture",
						"data":[{"index":0,"embedding":[1.0,0.0,0.0]}],
						"usage":{"prompt_tokens":1,"total_tokens":1}
					})).unwrap()
				}),
			)
			.route("/v1/models/fixture/endpoints", http::Method::GET, reply(|_: reinhardt::Request| async {
				reinhardt::Response::ok().with_json(&json!({"data":{
					"architecture":{"input_modalities":["text","image"]},
					"endpoints":[{"tag":"fixture/verified","context_length":128000}]
				}})).unwrap()
			}))
			.route("/v1/endpoints/zdr", http::Method::GET, reply(|_: reinhardt::Request| async {
				reinhardt::Response::ok().with_json(&json!({"data":[{"model_id":"fixture","tag":"fixture/verified"}]})).unwrap()
			}))
			.into_server_router(),
	)
}

/// The scripted model's served transport with its shared script and capture.
struct ScriptedModel {
	server: TestServerGuard,
	responses: Responses,
	requests: Requests,
	gate: Gate,
}

#[rstest::fixture]
async fn scripted_model(
	scripted_responses: Responses,
	captured_requests: Requests,
	model_gate: Gate,
	#[from(scripted_model_router)]
	#[with(scripted_responses.clone(), captured_requests.clone(), model_gate.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream_fixtures::upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) -> ScriptedModel {
	ScriptedModel {
		server,
		responses: scripted_responses,
		requests: captured_requests,
		gate: model_gate,
	}
}

/// A Node whose research Agent binds the core file Tools, served by the
/// scripted local model.
struct Batching {
	files: Vec<Value>,
	_runtime: RuntimeFixture,
	provider: TestServerGuard,
	f: Federation,
	app: TestApplication,
	token: String,
	task: Uuid,
	url: String,
	schema: String,
	root: tempfile::TempDir,
	responses: Arc<Mutex<VecDeque<Value>>>,
	requests: Arc<Mutex<Vec<Value>>>,
	gate: Gate,
}

const AGENT_VERSION: &str = "1.0.1";

impl Batching {
	async fn new(runtime: RuntimeFixture, model: ScriptedModel, slots: usize) -> Self {
		Self::with_files(runtime, model, slots, &[]).await
	}
	async fn with_files(
		runtime: RuntimeFixture,
		model: ScriptedModel,
		slots: usize,
		texts: &[String],
	) -> Self {
		Self::with_inputs(runtime, model, slots, texts, false).await
	}
	async fn with_inputs(
		runtime: RuntimeFixture,
		model: ScriptedModel,
		slots: usize,
		texts: &[String],
		images: bool,
	) -> Self {
		Self::configured(runtime, model, slots, texts, images, false).await
	}
	async fn configured(
		runtime: RuntimeFixture,
		model: ScriptedModel,
		slots: usize,
		texts: &[String],
		images: bool,
		deferred: bool,
	) -> Self {
		let ScriptedModel {
			server: provider,
			responses,
			requests,
			gate,
		} = model;
		let endpoint = provider.url.clone();
		let (mut f, url, schema) = runtime.parts();
		let root = tempfile::Builder::new()
			.prefix("aidash-tool-batches-")
			.tempdir()
			.unwrap();
		// The fixture model's 128000-token window gives file calls the 16 KiB
		// floor (#1168 decision 9), which the batch planner's budget allows.
		let profile = Profile {
			admission: true,
			storage: root.path().to_owned(),
			..Profile::default()
		};
		f.store.capabilities = Runtime::new(profile).unwrap();
		f.store.tool_slots = ToolSlots::new(slots);
		f.store = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				aidash_server::semantic::services::memory_recovery::initialize(
					outside,
					&f.store,
					root.path().join("recovery"),
				)
				.await
			},
		))
		.await
		.unwrap();
		let app = common::application(f.clone()).await;
		let (mut policy, token, task) =
			common::bootstrap_unassigned(&f, &app, &endpoint, false, true).await;
		let mut agent = f
			.registry
			.get(
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				"research",
				"1.0.0",
			)
			.await
			.unwrap();
		agent.version = AGENT_VERSION.into();
		agent.binding_normalization = None;
		if deferred {
			agent.config = json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Look up documents","exposure":{"version":"deferred@1"},"bindings":[]});
		}
		if images {
			let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
			let mut model = f.registry.get(&tenant, "model", "1.0.0").await.unwrap();
			model.version = AGENT_VERSION.into();
			model.config["modalities"] = json!(["text", "image"]);
			model.config["media_routes"] = json!([{
				"tag":"fixture/verified", "formats":["image/png"], "source":"fixture",
				"verified_at":chrono::Utc::now() - chrono::Duration::hours(1),
				"expires_at":chrono::Utc::now() + chrono::Duration::hours(1)
			}]);
			let (status, body) = common::post(&app, &token, "/api/registry", json!(model)).await;
			assert_eq!(status, 200, "{body}");
			let (status, body) = common::post(
				&app,
				&token,
				"/api/authorization/acme/catalog",
				json!({
					"node":aidash_domain::nodes::NodeName::derived("acme"),
					"entry":{"id":"model","version":AGENT_VERSION},"expected_revision":0,"enabled":true
				}),
			)
			.await;
			assert_eq!(status, 200, "{body}");
			agent.config["model"]["version"] = json!(AGENT_VERSION);
		}
		let mut files = Vec::new();
		let mut references = Vec::new();
		for (index, text) in texts.iter().enumerate() {
			let name = format!("note-{index}.txt");
			let (status, added) =
				common::tus_reference(&app, &token, &name, "text/plain", text.as_bytes()).await;
			assert_eq!(status, 200, "{added}");
			// Bind only what extraction has finished: the Run reads the
			// Reference set as soon as it is delegated, so an original that is
			// still extracting would refuse the first file call.
			let reference = added["reference"]["reference_id"].as_str().unwrap();
			let path = format!("/api/references/{reference}");
			let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
			loop {
				let (_, ready) = common::get(&app, &token, &path).await;
				if ready["state"] == "ready" && ready["extraction_state"] == "ready" {
					break;
				}
				assert!(tokio::time::Instant::now() < deadline, "{ready}");
				tokio::time::sleep(std::time::Duration::from_millis(100)).await;
			}
			files.push(added["reference"]["original"].clone());
			references.push(added["attachment"].clone());
		}
		if !references.is_empty() {
			let source = json!({"id":"batch-files","version":"1.0.0","kind":"source","name":{"en":"Batch files"},"description":{"en":"Immutable inputs"},"schema":{},"config":{"schema_version":1,"source":{"adapter":"reference_attachments","references":references}}});
			let (status, body) = common::post(&app, &token, "/api/registry", source).await;
			assert_eq!(status, 200, "{body}");
			let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"batch-files","version":"1.0.0"},"expected_revision":0,"enabled":true})).await;
			assert_eq!(status, 200, "{body}");
			agent.config["bindings"].as_array_mut().unwrap().push(json!({"kind":"source","target":{"registry_deployment":f.config.deployment,"id":"batch-files","version":"1.0.0"},"narrow":{}}));
		}
		let (status, body) = common::post(&app, &token, "/api/registry", json!(agent)).await;
		assert_eq!(status, 200, "{body}");
		let (status, body) = common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":AGENT_VERSION},"expected_revision":0,"enabled":true}))
		.await;
		assert_eq!(status, 200, "{body}");
		policy["subjects"][aidash_server::domain::qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
			"research",
			AGENT_VERSION,
		)] = json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
		common::replace_policy(&f.store, "acme", policy.clone()).await;
		Self {
			files,
			_runtime: runtime,
			provider,
			f,
			app,
			token,
			task,
			url,
			schema,
			root,
			responses,
			requests,
			gate,
		}
	}
	async fn close(self) {
		common::cleanup(self.f, &self.url, &self.schema).await;
		drop(self.root);
	}
	/// Admit `task` to the batching Agent and return its Run.
	async fn delegate(&self, task: Uuid) -> Run {
		self.delegate_as(task, AGENT_VERSION).await
	}
	async fn delegate_as(&self, task: Uuid, version: &str) -> Run {
		let (status, body) = common::post(
			&self.app,
			&self.token,
			&format!("/api/tasks/{task}/delegate"),
			json!({"node_id":self.f.config.deployment,"agent":{"id":"research","version":version}}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		self.f
			.store
			.runs(&TEST_FIXTURE)
			.await
			.unwrap()
			.into_iter()
			.find(|run| run.task_id == task)
			.unwrap()
	}
	/// A task in a fresh Thread, so earlier Runs never grow its context.
	async fn new_task(&self) -> Uuid {
		task_in_new_thread(self, "Batch", "Read files in one response").await
	}
	fn script(&self, calls: &[(&str, &str, Value)]) {
		let tool_calls = calls
			.iter()
			.map(|(id, name, arguments)| {
				json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}})
			})
			.collect::<Vec<_>>();
		self.responses
			.lock()
			.unwrap()
			.push_back(json!({"role":"assistant","content":null,"tool_calls":tool_calls}));
	}
	async fn enable_hosted_memory(&self, thread: Uuid) -> Uuid {
		self.f
			.store
			.keyless
			.declare_hosted_origin_of(&self.provider.url)
			.unwrap();
		let path = format!("/api/threads/{thread}/memory/learning");
		let (status, initial) = common::get(&self.app, &self.token, &path).await;
		assert_eq!(status, 200, "{initial}");
		assert!(initial["selection"].is_null(), "{initial}");
		let root = json!({"id":"research","version":AGENT_VERSION});
		let (status, active) = common::request(
			&self.app,
			&self.token,
			"PUT",
			&path,
			json!({
				"expected_revision":initial["revision"],
				"selection":{
					"extraction_agent":root,
					"consolidation_agent":root,
					"route":{"kind":"deployment_hosted"}
				}
			}),
		)
		.await;
		assert_eq!(status, 200, "{active}");
		assert_eq!(active["awaiting"], json!([]), "{active}");
		serde_json::from_value(active["duty_id"].clone()).unwrap()
	}
}

/// One worker step of a Run, observed from the persisted state before it.
struct Step {
	before: Run,
	after: Run,
	elapsed: Duration,
}

/// Drive the Run to completion with a real worker, recording every step.
async fn complete(f: &Federation, run: Uuid) -> Vec<Step> {
	let worker = Harness {
		federation: f.clone(),
	};
	let mut steps = Vec::new();
	for _ in 0..64 {
		let before = f.store.run(&TEST_FIXTURE, run).await.unwrap();
		if before.phase() == RunPhase::Completed {
			return steps;
		}
		let started = Instant::now();
		assert!(worker.worker_once().await.unwrap(), "{:?}", before.state);
		let elapsed = started.elapsed();
		let after = f.store.run(&TEST_FIXTURE, run).await.unwrap();
		assert!(
			!matches!(
				after.phase(),
				RunPhase::Failed | RunPhase::Cancelled | RunPhase::Waiting
			),
			"run stopped: phase={} error={:?}",
			after.phase(),
			after.causes
		);
		steps.push(Step {
			before,
			after,
			elapsed,
		});
	}
	panic!("run {run} did not complete");
}

fn tool_events(run: &Run) -> Vec<(String, String, Value)> {
	run.context
		.events()
		.filter_map(|event| match event {
			ContextEvent::Tool { call, result, .. } => Some((
				call.id.clone(),
				call.name.clone(),
				common::tool_receipt(result),
			)),
			_ => None,
		})
		.collect()
}

/// Journal events of one Run, in commit order.
async fn tool_journal(f: &Federation, run: Uuid) -> Vec<(String, String)> {
	f.store
		.events(&TEST_FIXTURE, 0, None, 10_000)
		.await
		.unwrap()
		.into_iter()
		.filter(|event| {
			event.kind.starts_with("tool.") && event.data["run_id"] == json!(run.to_string())
		})
		.map(|event| {
			(
				event.kind,
				event.data["idempotency_key"].as_str().unwrap().to_owned(),
			)
		})
		.collect()
}

/// One raw invocation journal row of a Run.
#[derive(Debug)]
struct Journaled {
	idempotency_key: String,
	tool: String,
	status: String,
	replay_safe: bool,
	input: Value,
	result: Option<Value>,
}

async fn invocations(f: &Federation, run: Uuid) -> Vec<Journaled> {
	sqlx::query_as::<_, (String, String, String, bool, Value, Option<Value>)>(
		"SELECT idempotency_key, tool, status, replay_safe, input, result FROM invocations WHERE run_id = $1 ORDER BY idempotency_key",
	)
	.bind(run)
	.fetch_all(f.store.pool.fixture_driver())
	.await
	.unwrap()
	.into_iter()
	.map(
		|(idempotency_key, tool, status, replay_safe, input, result)| Journaled {
			idempotency_key,
			tool,
			status,
			replay_safe,
			input,
			result,
		},
	)
	.collect()
}

#[rstest::rstest]
#[tokio::test]
async fn model_response_reads_run_as_one_batch_and_are_adopted_in_call_order(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	// Arrange: a Node ceiling of two, one text file in the Reference set.
	let b = Batching::with_files(runtime, scripted_model, 2, &["東京の資料\n".repeat(4)]).await;
	let run = b.delegate(b.task).await;
	let file = &b.files[0];
	// A search page is a JSON result bounded by the Node's search-page limit
	// (#1168 decision 10), not free text: the planner charges its encoded
	// bytes, so the page and the bounded read share one batch.
	b.script(&[
		(
			"provider-search",
			"file_search",
			json!({"query":"東京","mode":"literal","scope":"references"}),
		),
		(
			"provider-read",
			"file_read",
			json!({"file_id":file["file_id"],"representation":"text","max_bytes":64}),
		),
	]);
	// Act: a real worker infers, executes the batch and finishes the Run.
	let steps = complete(&b.f, run.id).await;
	// Assert: one step admitted, executed and adopted both calls.
	let batch = steps
		.iter()
		.find(|step| step.before.phase() == RunPhase::ToolCall)
		.expect("the model response entered ToolCall");
	let before = batch.before.state.tool().unwrap();
	assert_eq!(before.cursor, 0);
	assert_eq!(before.response.tool_calls.len(), 2);
	let after = batch.after.state.tool().unwrap();
	assert_eq!(after.cursor, 2, "both calls must be adopted by one step");
	assert_eq!(after.batch_end, None);
	let epoch = before.response_epoch;
	let keys = [0, 1].map(|index| format!("{}:{epoch}:{index}", run.id));
	let journal = invocations(&b.f, run.id).await;
	assert_eq!(
		journal
			.iter()
			.map(|row| (
				row.idempotency_key.as_str(),
				row.tool.as_str(),
				row.status.as_str(),
				row.replay_safe
			))
			.collect::<Vec<_>>(),
		vec![
			(keys[0].as_str(), "file_search", "COMPLETED", true),
			(keys[1].as_str(), "file_read", "COMPLETED", true),
		]
	);
	// Admission journals both calls before either completes.
	let events = tool_journal(&b.f, run.id).await;
	assert_eq!(events.len(), 4, "{events:?}");
	assert!(events[..2].iter().all(|(kind, _)| kind == "tool.started"));
	assert_eq!(
		events[..2].iter().map(|(_, key)| key).collect::<Vec<_>>(),
		vec![&keys[0], &keys[1]]
	);
	assert!(events[2..].iter().all(|(kind, _)| kind == "tool.completed"));
	// Observations keep the model's order and provider call IDs; each result
	// carries its own read receipt rather than a shared batch snapshot.
	let finished = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	assert_eq!(finished.phase(), RunPhase::Completed);
	let observed = tool_events(&finished);
	assert_eq!(
		observed
			.iter()
			.map(|(id, name, _)| (id.as_str(), name.as_str()))
			.collect::<Vec<_>>(),
		vec![
			("provider-search", "file_search"),
			("provider-read", "file_read")
		]
	);
	let (_, _, search) = &observed[0];
	let (_, _, read) = &observed[1];
	assert_eq!(search["matches"][0]["file_id"], file["file_id"], "{search}");
	assert!(
		read["content"].as_str().unwrap().starts_with("東京"),
		"{read}"
	);
	for (index, result) in [search, read].into_iter().enumerate() {
		assert!(result.get("error").is_none(), "{result}");
		assert_eq!(
			result["area_id"],
			json!(run_area(&b, &run).await),
			"{result}"
		);
		assert!(result["revision"].is_i64(), "{result}");
		assert!(result["generation"].is_i64(), "{result}");
		assert_eq!(
			journal[index]
				.result
				.as_ref()
				.map(common::tool_receipt)
				.as_ref(),
			Some(result),
			"the journal holds the adopted result"
		);
	}
	// The Run then proceeds normally: the next inference sees both results.
	let requests = b.requests.lock().unwrap().clone();
	assert_eq!(requests.len(), 2, "{requests:?}");
	let next = requests[1].to_string();
	let (search_at, read_at) = (
		next.find("provider-search")
			.expect("search result reaches inference"),
		next.find("provider-read")
			.expect("read result reaches inference"),
	);
	assert!(search_at < read_at);
	b.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn batched_reads_share_the_working_area_row(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	// Arrange: a Run positioned at a search plus read response. The search page
	// is JSON-bounded and the read is bounded, so both share one batch.
	let b = Batching::with_files(runtime, scripted_model, 2, &["東京\n".to_owned()]).await;
	let run = b.delegate(b.task).await;
	let file = &b.files[0];
	b.script(&[
		(
			"provider-search",
			"file_search",
			json!({"query":"東京","mode":"literal","scope":"references"}),
		),
		(
			"provider-read",
			"file_read",
			json!({"file_id":file["file_id"],"representation":"text","max_bytes":64}),
		),
	]);
	let worker = Harness {
		federation: b.f.clone(),
	};
	while b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap().phase() != RunPhase::ToolCall {
		assert!(worker.worker_once().await.unwrap());
	}
	// Another reader holds a shared lock on the Working Area row.
	let area: Uuid = serde_json::from_value(run_area(&b, &run).await).unwrap();
	let mut reader = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::scalar_one::<Uuid>(
		&mut *reader,
		aidash_server::database::lock_order::LockResource::CoreExecutionScopes,
		vec![aidash_server::database::lock_order::LockKey::Uuid(area)],
		aidash_server::database::lock_order::LockMode::Share,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("core_execution_scopes"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(area)))
			.to_owned(),
	)
	.await
	.unwrap();
	// Act: the batch runs while the shared lock is held.
	let step = tokio::time::timeout(Duration::from_secs(20), worker.worker_once()).await;
	reader.rollback().await.unwrap();
	// Assert: batched reads never wait for an exclusive Working Area lock.
	assert!(
		step.expect("batched reads must not take an exclusive area lock")
			.unwrap()
	);
	let after = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	assert_eq!(after.state.tool().unwrap().cursor, 2);
	b.close().await;
}

/// Block a dispatch or its result write. Neither fixture lock touches the
/// policy row, so only the worker can keep the Authority Change waiting.
async fn hold_batch_row(
	store: &Store,
	table: &'static str,
	row: reinhardt::query::SimpleExpr,
) -> (aidash_server::database::native::Transaction, i32) {
	use reinhardt::query::{IntoIden, Query, SimpleExpr};
	let resource = match table {
		"authorization_bundles" => {
			aidash_server::database::lock_order::LockResource::AuthorizationBundles
		}
		"authorization_execution" => {
			aidash_server::database::lock_order::LockResource::AuthorizationExecution
		}
		"core_execution_scopes" => {
			aidash_server::database::lock_order::LockResource::CoreExecutionScopes
		}
		"tasks" => aidash_server::database::lock_order::LockResource::Tasks,
		"task_executions" => aidash_server::database::lock_order::LockResource::TaskExecutions,
		"threads" => aidash_server::database::lock_order::LockResource::Threads,
		other => panic!("unexpected table in hold_batch_row: {other}"),
	};
	let mut holder = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let pid: i32 = aidash_server::database::lock_order::scalar_one(
		&mut holder,
		resource,
		vec![aidash_server::database::lock_order::LockKey::All],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		None,
		Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_backend_pid".into_iden(),
				vec![],
			))
			.from(table)
			.and_where(row)
			.to_owned(),
	)
	.await
	.unwrap();
	(holder, pid)
}

#[rstest::rstest]
#[case::policy_busy(true)]
#[case::revoked_after_drain(false)]
#[tokio::test]
async fn a_policy_change_must_wait_for_the_running_batch_and_fence_the_next_one(
	#[case] expire: bool,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	use aidash_server::{authorization::Authorization, database::authority_change};
	use reinhardt::query::{Expr, ExprTrait as _};

	// A single response spans two batches. The second pair has no admission
	// yet when the administrator withdraws permission to invoke tools.
	let text = "batch input\n".repeat(16);
	let b = Batching::with_files(runtime, scripted_model, 2, std::slice::from_ref(&text)).await;
	let run = b.delegate(b.task).await;
	let input = |limit: usize| {
		json!({
			"file_id":b.files[0]["file_id"], "representation":"text", "max_bytes":limit
		})
	};
	b.script(&[
		("first", "file_read", input(64)),
		("second", "file_read", input(80)),
		("third", "file_read", input(96)),
		("fourth", "file_read", input(112)),
	]);
	let worker = Harness {
		federation: b.f.clone(),
	};
	let store = &b.f.store;
	let epoch = loop {
		let current = store.run(&TEST_FIXTURE, run.id).await.unwrap();
		if current.phase() == RunPhase::ToolCall {
			break current.state.tool().unwrap().response_epoch;
		}
		assert!(worker.worker_once().await.unwrap(), "{:?}", current.state);
	};
	let keys = [0, 1, 2, 3].map(|index| format!("{}:{epoch}:{index}", run.id));
	let admin = common::administrator_token(&store.pool).await;
	let policy = Authorization {
		pool: store.pool.clone(),
	};
	let before = policy.snapshot("acme").await.unwrap();
	let mut bundle = json!(before.bundle);
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"withdraw-tools", "effect":"deny", "subjects":{"any":true},
		"actions":["tool.invoke"], "resources":{"kinds":["*"]}
	}));
	let area: Uuid = serde_json::from_value(run_area(&b, &run).await).unwrap();
	let (holder, pid) = hold_batch_row(
		store,
		"core_execution_scopes",
		Expr::col("id").eq(Expr::value(area)),
	)
	.await;
	let change = async {
		// STARTED proves only admission. Require two real database waiters
		// behind our row before attempting the change.
		common::wait_for_blocked(&store.pool, pid, 2).await;
		let admitted = invocations(&b.f, run.id).await;
		assert_eq!(admitted.len(), 2);
		for (row, key) in admitted.iter().zip(&keys) {
			assert_eq!(&row.idempotency_key, key);
			assert_eq!(row.status, "STARTED");
			assert!(row.result.is_none());
		}
		// Exercise the deadline during dispatch. For a successful change,
		// let both reads proceed but block the second result's commit.
		let holder = if expire {
			holder
		} else {
			let (record, writer) = hold_batch_row(
				store,
				"invocations",
				Expr::col("idempotency_key").eq(Expr::value(keys[1].as_str())),
			)
			.await;
			holder.rollback().await.unwrap();
			common::wait_for_blocked(&store.pool, writer, 1).await;
			record
		};
		let request = common::post(
			&b.app,
			&admin,
			"/api/authorization/acme",
			json!({"expected_revision":before.revision, "bundle":bundle}),
		);
		tokio::pin!(request);
		tokio::select! {
			result = &mut request => panic!("change returned before the batch drained: {result:?}"),
			() = async {
				while authority_change::is_clear(&store.pool, "acme").await {
					tokio::time::sleep(Duration::from_millis(10)).await;
				}
			} => {}
		}
		if expire {
			let (status, body) = request.await;
			assert_eq!(status, 503, "{body}");
			assert_eq!(body["error"], "POLICY_BUSY");
			assert_eq!(
				policy.snapshot("acme").await.unwrap().revision,
				before.revision
			);
			holder.rollback().await.unwrap();
		} else {
			holder.rollback().await.unwrap();
			let (status, body) = request.await;
			assert_eq!(status, 200, "{body}");
			// Read independently as soon as the change returns, before
			// joining the worker. Both results must already be adopted.
			let saved = store.run(&TEST_FIXTURE, run.id).await.unwrap();
			assert_eq!(saved.state.tool().unwrap().cursor, 2);
			assert_eq!(tool_events(&saved).len(), 2);
			assert_eq!(
				policy.snapshot("acme").await.unwrap().revision,
				before.revision + 1
			);
		}
	};
	let (step, ()) = tokio::time::timeout(Duration::from_secs(60), async {
		tokio::join!(worker.worker_once(), change)
	})
	.await
	.expect("the authority wait and both reads must finish");
	assert!(step.unwrap());
	let first = store.run(&TEST_FIXTURE, run.id).await.unwrap();
	assert_eq!(first.state.tool().unwrap().cursor, 2);
	assert_eq!(first.state.tool().unwrap().batch_end, None);

	assert!(worker.worker_once().await.unwrap());
	let after = store.run(&TEST_FIXTURE, run.id).await.unwrap();
	let count = if expire {
		assert_eq!(after.control, aidash_domain::RunControl::Active);
		4
	} else {
		assert_eq!(after.control, aidash_domain::RunControl::Paused);
		assert_eq!(
			after.causes.wait_detail(),
			Some("file_read: tool.invoke was denied")
		);
		2
	};
	assert_eq!(after.state.tool().unwrap().cursor, count);
	assert_eq!(b.requests.lock().unwrap().len(), 1);
	let observed = tool_events(&after);
	let journal = invocations(&b.f, run.id).await;
	assert_eq!(observed.len(), count);
	assert_eq!(journal.len(), count);
	let ids = ["first", "second", "third", "fourth"];
	for (index, (id, _, result)) in observed.iter().enumerate() {
		assert_eq!(id, ids[index]);
		assert_eq!(journal[index].idempotency_key, keys[index]);
		assert_eq!(journal[index].status, "COMPLETED");
		assert_eq!(
			journal[index]
				.result
				.as_ref()
				.map(common::tool_receipt)
				.as_ref(),
			Some(result)
		);
		assert_eq!(result["policy_revision"], before.revision);
		assert_eq!(result["content"], &text[..64 + 16 * index]);
	}
	let events = tool_journal(&b.f, run.id).await;
	assert_eq!(events.len(), 2 * count);
	for key in &keys[..count] {
		for kind in ["tool.started", "tool.completed"] {
			assert_eq!(
				events
					.iter()
					.filter(|(k, id)| k == kind && id == key)
					.count(),
				1
			);
		}
	}
	b.close().await;
}

async fn run_area(b: &Batching, run: &Run) -> Value {
	let (status, area) = common::get(
		&b.app,
		&b.token,
		&format!("/api/executions/{}/execution-scope", run.id),
	)
	.await;
	assert_eq!(status, 200, "{area}");
	area["id"].clone()
}

/// A leased Run positioned at a two-call model response.
async fn leased_tool_run(b: &Batching) -> (Run, Uuid) {
	let run = b.delegate(b.task).await;
	let worker = Uuid::new_v4();
	let mut leased = b.f.store.lease_run(worker, 30).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	leased.state = RunState::ToolCall(Box::new(common::tool_call(
		json!({"included_input_seq":leased.observed_input_seq}),
	)));
	leased.state.tool_mut().unwrap().batch_end = Some(2);
	(leased, worker)
}

fn batch_calls(run: &Run) -> (Vec<String>, Vec<Value>) {
	let keys = (0..2)
		.map(|index| format!("{}:7:{index}", run.id))
		.collect();
	let inputs = vec![
		json!({"query":"東京","mode":"literal","scope":"references"}),
		json!({"file_id":Uuid::new_v4(),"representation":"text"}),
	];
	(keys, inputs)
}

async fn admit(
	store: &Store,
	run: &Run,
	worker: Uuid,
	keys: &[String],
	inputs: &[Value],
) -> aidash_server::Result<Vec<Invocation>> {
	let names = ["file_search", "file_read"];
	let calls = keys
		.iter()
		.zip(names)
		.zip(inputs)
		.map(|((key, name), input)| (key.as_str(), name, input))
		.collect::<Vec<_>>();
	store
		.invocation_start_batch(&TEST_FIXTURE, run, worker, &calls)
		.await
		.map(|invocations| invocations.into_iter().map(|(row, _)| row).collect())
}

#[rstest::rstest]
#[tokio::test]
async fn batch_admission_journals_every_call_with_the_run_and_replays_unchanged(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	// Arrange
	let b = Batching::new(runtime, scripted_model, 1).await;
	let (run, worker) = leased_tool_run(&b).await;
	let (keys, inputs) = batch_calls(&run);
	// Act
	let admitted = admit(&b.f.store, &run, worker, &keys, &inputs)
		.await
		.unwrap();
	// Assert: one STARTED replay-safe row per call and the persisted batch end.
	assert_eq!(
		admitted
			.iter()
			.map(|row| (
				row.idempotency_key.clone(),
				row.status.clone(),
				row.replay_safe
			))
			.collect::<Vec<_>>(),
		keys.iter()
			.map(|key| (key.clone(), "STARTED".to_owned(), true))
			.collect::<Vec<_>>()
	);
	let journal = invocations(&b.f, run.id).await;
	assert_eq!(journal.len(), 2);
	assert_eq!(
		journal.iter().map(|row| &row.input).collect::<Vec<_>>(),
		inputs.iter().collect::<Vec<_>>()
	);
	let stored = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	assert_eq!(stored.phase(), RunPhase::ToolCall);
	assert_eq!(stored.state.tool().unwrap().batch_end, Some(2));
	assert_eq!(stored.revision, run.revision + 1);
	// Act: complete the first call, then admit the same batch again (restart).
	b.f.store
		.invocation_finish(&TEST_FIXTURE, &run, worker, &keys[0], &json!({"done":0}))
		.await
		.unwrap();
	let readmitted = admit(&b.f.store, &run, worker, &keys, &inputs)
		.await
		.unwrap();
	// Assert: existing rows are returned unchanged, never duplicated or restarted.
	assert_eq!(readmitted[0].status, "COMPLETED");
	assert_eq!(readmitted[0].result, Some(json!({"done":0})));
	assert_eq!(readmitted[1].status, "STARTED");
	assert!(readmitted.iter().all(|row| row.replay_safe));
	assert_eq!(invocations(&b.f, run.id).await.len(), 2);
	assert_eq!(
		tool_journal(&b.f, run.id).await,
		vec![
			("tool.started".to_owned(), keys[0].clone()),
			("tool.started".to_owned(), keys[1].clone()),
			("tool.completed".to_owned(), keys[0].clone()),
		]
	);
	// A crash between journaling an Agent refusal and advancing the Run cursor
	// must preserve its trusted classification. It never becomes tool-supplied data.
	let refusal = json!({"error": "offset must be nonnegative"});
	b.f.store
		.finish_invocation(&TEST_FIXTURE, &run, worker, &keys[1], &refusal, None, true)
		.await
		.unwrap();
	let recovered = admit(&b.f.store, &run, worker, &keys, &inputs)
		.await
		.unwrap();
	assert!(!recovered[0].agent_refusal);
	assert!(recovered[1].agent_refusal);
	assert_eq!(recovered[1].result.as_ref(), Some(&refusal));
	assert!(
		serde_json::to_value(&recovered[1])
			.unwrap()
			.get("agent_refusal")
			.is_none()
	);
	b.close().await;
}

#[derive(Clone, Copy, Debug)]
enum Rejection {
	NewerInput,
	OtherWorker,
	ExpiredLease,
	ConflictingCall,
}

#[rstest::rstest]
#[case::newer_input(Rejection::NewerInput)]
#[case::lost_lease(Rejection::OtherWorker)]
#[case::expired_lease(Rejection::ExpiredLease)]
#[case::conflicting_later_call(Rejection::ConflictingCall)]
#[tokio::test]
async fn rejected_batch_admission_writes_nothing(
	#[case] rejection: Rejection,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	// Arrange
	let b = Batching::new(runtime, scripted_model, 1).await;
	let (run, mut worker) = leased_tool_run(&b).await;
	let (keys, inputs) = batch_calls(&run);
	let driver = b.f.store.pool.fixture_driver();
	let mut existing = 0;
	match rejection {
		Rejection::NewerInput => {
			sqlx::query(
				"INSERT INTO run_inputs (run_id, tenant, sender, content, idempotency_key) VALUES ($1, (SELECT tenant FROM task_executions WHERE id = $1), 'human', 'correction', $2)",
			)
			.bind(run.id)
			.bind(format!("human:{}:{}", run.id, Uuid::new_v4()))
			.execute(driver)
			.await
			.unwrap();
		}
		Rejection::OtherWorker => worker = Uuid::new_v4(),
		Rejection::ExpiredLease => {
			sqlx::query(
				"UPDATE run_leases SET until = CURRENT_TIMESTAMP - INTERVAL '1 second' WHERE run_id = $1",
			)
			.bind(run.id)
			.execute(driver)
			.await
			.unwrap();
		}
		Rejection::ConflictingCall => {
			// The later key is already journaled for a different input.
			let mut sequential = run.clone();
			sequential.state.tool_mut().unwrap().batch_end = None;
			b.f.store
				.invocation_start(
					&TEST_FIXTURE,
					&sequential,
					worker,
					&keys[1],
					"file_read",
					&json!({"file_id":Uuid::new_v4(),"representation":"text"}),
					true,
				)
				.await
				.unwrap();
			existing = 1;
		}
	}
	let stored = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	let events = tool_journal(&b.f, run.id).await;
	// Act
	let result = admit(&b.f.store, &run, worker, &keys, &inputs).await;
	// Assert: no row, event or Run update survives a rejected admission.
	assert!(
		match rejection {
			// A newer Run input makes the response stale before any effect.
			Rejection::NewerInput => matches!(result, Err(Error::StaleInference)),
			_ => matches!(result, Err(Error::Conflict(_))),
		},
		"{rejection:?}: {result:?}"
	);
	let journal = invocations(&b.f, run.id).await;
	assert_eq!(journal.len(), existing, "{journal:?}");
	assert!(journal.iter().all(|row| row.idempotency_key != keys[0]));
	assert_eq!(tool_journal(&b.f, run.id).await, events);
	let unchanged = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	assert_eq!(unchanged.revision, stored.revision);
	assert_eq!(
		unchanged
			.state
			.tool()
			.ok()
			.and_then(|state| state.batch_end),
		None
	);
	b.close().await;
}

fn percentile(samples: &mut [Duration], percentile: usize) -> Duration {
	samples.sort();
	samples[((samples.len() - 1) * percentile) / 100]
}

fn report(label: &str, samples: &mut [Duration]) {
	let (p50, p95) = (percentile(samples, 50), percentile(samples, 95));
	println!(
		"{label:<44} n={:<3} p50={:>8.2}ms p95={:>8.2}ms",
		samples.len(),
		p50.as_secs_f64() * 1e3,
		p95.as_secs_f64() * 1e3
	);
}

/// Wall time of the worker steps that executed one model response's calls.
fn tool_phase(steps: &[Step]) -> (Duration, usize) {
	let tool_steps = steps
		.iter()
		.filter(|step| step.before.phase() == RunPhase::ToolCall)
		.filter(|step| {
			let before = step.before.state.tool().unwrap();
			before.cursor < before.response.tool_calls.len()
		})
		.collect::<Vec<_>>();
	(
		tool_steps.iter().map(|step| step.elapsed).sum(),
		tool_steps.len(),
	)
}

#[rstest::rstest]
#[tokio::test]
async fn tool_parallelism_rollback_refuses_unfinished_runs_pinning_shared_read_tools(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	use reinhardt::db::{
		backends::{DatabaseConnection, dialect::PostgresBackend},
		migrations::{DatabaseMigrationExecutor, FilesystemSource, MigrationSource},
	};
	// Arrange: an Agent stores no parallelism field, yet its admitted
	// Run pins the shared-read file tools' provider contracts.
	let b = Batching::new(runtime, scripted_model, 1).await;
	let run = b.delegate(b.task).await;
	assert!(
		run.context
			.binding_snapshot
			.as_ref()
			.unwrap()
			.bindings
			.iter()
			.any(|binding| binding.definition.config["operation"] == "file_read")
	);
	let migration = FilesystemSource::new(
		std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"),
	)
	.all_migrations()
	.await
	.unwrap()
	.into_iter()
	.find(|m| m.app_label == "registry" && m.name == "0021_tool_parallelism")
	.unwrap();
	// The rollback guard reads the Runs of every Tenant, which row-level security
	// shows only to a login that bypasses it.
	let admin = common::admin_pool(b.f.store.pool.fixture_driver()).await;
	// The guard names the table as it was before #1009 (`runs`); a view under
	// that name stands in for `task_executions` while it is checked.
	sqlx::query("CREATE VIEW public.runs AS SELECT * FROM public.task_executions")
		.execute(&admin)
		.await
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(DatabaseConnection::new(Arc::new(
		PostgresBackend::new(admin.clone()),
	)));
	// Act / Assert: the unfinished Run refuses the rollback.
	let error = executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap_err();
	assert!(
		error
			.to_string()
			.contains("unfinished Runs pin shared-read tool contracts"),
		"{error}"
	);
	// Act / Assert: a finished Run never resolves its tools again.
	complete(&b.f, run.id).await;
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	sqlx::query("DROP VIEW public.runs")
		.execute(&admin)
		.await
		.unwrap();
	b.close().await;
}

/// Prints latency only; it asserts nothing about speedup.
#[rstest::rstest]
#[tokio::test]
#[ignore = "benchmark: run with -- --ignored --nocapture"]
async fn tool_batch_latency_benchmark(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	const ITERATIONS: usize = 10;
	const READS: usize = 4;
	let texts: Vec<_> = (0..READS)
		.map(|index| {
			format!(
				"{index} {}",
				"東京の資料 with a few searchable words\n".repeat(16)
			)
		})
		.collect();
	let b = Batching::with_files(runtime, scripted_model, 4, &texts).await;
	let first = b.delegate(b.task).await;
	complete(&b.f, first.id).await;
	let mut sequential = b.f.clone();
	sequential.store.tool_slots = ToolSlots::new(1);
	for (workload, writes) in [("reads", false), ("interleaved read/write", true)] {
		for (label, federation) in [("parallelism 1", &sequential), ("parallelism 4", &b.f)] {
			let mut tool_phases = Vec::new();
			let mut whole = Vec::new();
			let mut step_counts = Vec::new();
			for iteration in 0..ITERATIONS {
				let task = b.new_task().await;
				let run = b.delegate(task).await;
				let mut calls = Vec::new();
				for (index, file) in b.files.iter().enumerate() {
					if writes && index == READS / 2 {
						calls.push((
							"write".to_owned(),
							"workspace_message",
							json!({"content":format!("progress {iteration}")}),
						));
					}
					calls.push((
						format!("read-{index}"),
						"file_read",
						json!({"file_id":file["file_id"],"representation":"text","max_bytes":512}),
					));
				}
				b.script(
					&calls
						.iter()
						.map(|(id, name, input)| (id.as_str(), *name, input.clone()))
						.collect::<Vec<_>>(),
				);
				let started = Instant::now();
				let steps = complete(federation, run.id).await;
				whole.push(started.elapsed());
				let (phase, count) = tool_phase(&steps);
				tool_phases.push(phase);
				step_counts.push(count);
				let observed = tool_events(&b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap());
				assert_eq!(observed.len(), calls.len());
			}
			let workload = format!("{workload} ({label})");
			println!(
				"{workload}: tool steps per response {:?}",
				step_counts.iter().max()
			);
			report(&format!("{workload} tool phase"), &mut tool_phases);
			report(&format!("{workload} whole run"), &mut whole);
		}
	}
	// Admission alone: one batch transaction versus one per call.
	let mut batched = Vec::new();
	let mut separate = Vec::new();
	for iteration in 0..ITERATIONS {
		let task = b.new_task().await;
		let run = b.delegate(task).await;
		let worker = Uuid::new_v4();
		let mut leased = b.f.store.lease_run(worker, 30).await.unwrap().unwrap();
		assert_eq!(leased.id, run.id);
		leased.state = RunState::ToolCall(Box::new(common::tool_call(
			json!({"included_input_seq":leased.observed_input_seq}),
		)));
		let input = json!({"file_id":Uuid::new_v4(),"representation":"text"});
		let keys = (0..READS)
			.map(|index| format!("{}:{iteration}:{index}", run.id))
			.collect::<Vec<_>>();
		leased.state.tool_mut().unwrap().batch_end = Some(READS);
		let calls = keys
			.iter()
			.map(|key| (key.as_str(), "file_read", &input))
			.collect::<Vec<_>>();
		let started = Instant::now();
		b.f.store
			.invocation_start_batch(&TEST_FIXTURE, &leased, worker, &calls)
			.await
			.unwrap();
		batched.push(started.elapsed());
		leased.state.tool_mut().unwrap().batch_end = None;
		let started = Instant::now();
		for key in &keys {
			b.f.store
				.invocation_start(
					&TEST_FIXTURE,
					&leased,
					worker,
					&format!("{key}:sequential"),
					"file_read",
					&input,
					true,
				)
				.await
				.unwrap();
		}
		separate.push(started.elapsed());
		let mut release = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *release,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new("phase"), "COMPLETED")
					.value(Alias::new("lease_owner"), Option::<Uuid>::None)
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.id)));
			},
		)
		.await
		.unwrap();
		aidash_server::database::lock_order::execute_delete_for(
			&mut *release,
			aidash_server::database::lock_order::LockResource::RunLeases,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
			true,
			|delete| {
				delete.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)));
			},
		)
		.await
		.unwrap();
		release.commit().await.unwrap();
	}
	report(
		&format!("admission of {READS} calls (one batch tx)"),
		&mut batched,
	);
	report(
		&format!("admission of {READS} calls (one tx per call)"),
		&mut separate,
	);
	b.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_invocation_records_the_tenant_secret_it_carried_and_others_stay_null(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	use sqlx::Row as _;
	// Arrange
	let b = Batching::new(runtime, scripted_model, 1).await;
	let (run, worker) = leased_tool_run(&b).await;
	let (keys, inputs) = batch_calls(&run);
	admit(&b.f.store, &run, worker, &keys, &inputs)
		.await
		.unwrap();
	let record = aidash_application::tenant_secrets::SecretRecord {
		id: Uuid::now_v7(),
		version: "12".into(),
		host: "api.example.test".into(),
	};
	// Act: the first call carried this Tenant Secret, the second carried none.
	b.f.store
		.invocation_secret(&TEST_FIXTURE, &keys[0], &record)
		.await
		.unwrap();
	// Assert: only the first row names the secret, its pinned version and host.
	let rows = sqlx::query(
		"SELECT idempotency_key, tenant_secret_id, tenant_secret_version, tenant_secret_host \
		 FROM invocations WHERE run_id = $1 ORDER BY idempotency_key",
	)
	.bind(run.id)
	.fetch_all(b.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(rows.len(), 2);
	assert_eq!(rows[0].get::<String, _>(0), keys[0]);
	assert_eq!(rows[0].get::<Option<Uuid>, _>(1), Some(record.id));
	assert_eq!(rows[0].get::<Option<String>, _>(2).as_deref(), Some("12"));
	assert_eq!(
		rows[0].get::<Option<String>, _>(3).as_deref(),
		Some("api.example.test")
	);
	assert_eq!(rows[1].get::<Option<Uuid>, _>(1), None);
	assert_eq!(rows[1].get::<Option<String>, _>(2), None);
	assert_eq!(rows[1].get::<Option<String>, _>(3), None);
	b.close().await;
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offloaded_result_remains_in_the_journal_without_an_extraction_job(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(4)
				.thread_stack_size(16 * 1024 * 1024)
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
					let b = Batching::with_files(
						runtime,
						scripted_model,
						1,
						&["\u{0001}".repeat(7000)],
					)
					.await;
					let run = b.delegate(b.task).await;
					// JSON escaping makes this result exceed a quarter of the model window
					// while remaining within the file tool's admitted byte limit.
					let file = &b.files[0];
					b.script(&[(
						"large-read",
						"file_read",
						json!({
							"file_id": file["file_id"], "representation":"text", "max_bytes":7000
						}),
					)]);
					let worker = Harness {
						federation: b.f.clone(),
					};
					while b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap().phase()
						!= RunPhase::ToolCall
					{
						assert!(worker.worker_once().await.unwrap());
					}
					tokio::time::timeout(Duration::from_secs(30), worker.worker_once())
						.await
						.expect("offloading step must finish")
						.unwrap();
					let after = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
					let result = tool_events(&after)
						.into_iter()
						.find(|(id, _, _)| id == "large-read")
						.unwrap()
						.2;
					assert_eq!(
						result["contract"], "aidash.context.offloaded-result/1",
						"{result}"
					);
					let from = result["journal"]["from_seq"].as_i64().unwrap();
					let pool = b.f.store.pool.fixture_driver().clone();
					let next = async {
						tokio::time::timeout(Duration::from_secs(75), async {
							loop {
								if worker.worker_once().await.unwrap() {
									break;
								}
								tokio::time::sleep(Duration::from_millis(100)).await;
							}
						})
						.await
						.expect("the next worker step must run");
					};
					next.await;
					let event: Value = sqlx::query_scalar(
						"SELECT event FROM run_context_events WHERE run_id=$1 AND seq=$2",
					)
					.bind(run.id)
					.bind(from)
					.fetch_one(&pool)
					.await
					.unwrap();
					assert!(event.to_string().contains("large-read"));
					assert!(
						!event
							.to_string()
							.contains("aidash.context.offloaded-result/1")
					);
					let jobs: Vec<Value> = sqlx::query_scalar(
						"SELECT input FROM memory_engine_jobs WHERE provider_id = 'aidash.memory'",
					)
					.fetch_all(&pool)
					.await
					.unwrap();
					assert!(
						!jobs
							.iter()
							.any(|job| job["kind"] == "offloaded_range"
								&& job["run"] == json!(run.id))
					);
					let after = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
					assert_ne!(after.phase(), RunPhase::Failed, "{:?}", after.causes);
					b.close().await;
				});
		})
		.unwrap()
		.join()
		.unwrap();
}

async fn wait_for_closing_job(pool: &sqlx::PgPool, run: Uuid) -> Value {
	use reinhardt::query::{
		Alias, BinOper, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
		QueryStatementBuilder as _, types::PgBinOper,
	};
	let jobs = Query::select()
		.column(Alias::new("input"))
		.from(Alias::new("memory_engine_jobs"))
		.and_where(
			Expr::col("input")
				.binary(
					BinOper::PgOperator(PgBinOper::JsonGetAsText),
					Expr::value("run"),
				)
				.eq(run.to_string()),
		)
		.to_string(PostgresQueryBuilder);
	tokio::time::timeout(Duration::from_secs(15), async {
		loop {
			let jobs: Vec<Value> = sqlx::query_scalar(&jobs).fetch_all(pool).await.unwrap();
			assert!(
				!jobs.iter().any(|job| job["kind"] == "offloaded_range"),
				"{jobs:?}"
			);
			if let Some(job) = jobs.into_iter().find(|job| job["kind"] == "closing_run") {
				break job;
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("normal Run completion must enqueue extraction")
}

#[rstest::rstest]
#[tokio::test]
async fn closing_extraction_rebuilds_text_after_an_image_and_a_text_tool(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	use base64::Engine as _;
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};

	let fact = "The image was supplied by Kestrel.";
	let b = Batching::with_inputs(runtime, scripted_model, 1, &[fact.into()], true).await;
	let thread =
		b.f.store
			.task(&TEST_FIXTURE, b.task)
			.await
			.unwrap()
			.thread_id;
	b.enable_hosted_memory(thread).await;
	let run = b.delegate(b.task).await;
	let png = include_bytes!("support/media/pixel.png");
	let encoded = base64::engine::general_purpose::STANDARD.encode(png);
	let (status, attachment) = common::tus_attach(
		&b.app,
		&b.token,
		&thread.to_string(),
		"sample.png",
		"image/png",
		png,
	)
	.await;
	assert_eq!(status, 200, "{attachment}");
	let (status, sent) = common::post(&b.app, &b.token, &format!("/api/threads/{thread}/channel-messages"),
		json!({"content":"Inspect this", "idempotency_key":Uuid::new_v4(), "attachment_ids":[attachment["id"]]})).await;
	assert_eq!(status, 200, "{sent}");
	b.script(&[("observe", "thread_observe", json!({}))]);
	b.script(&[(
		"image-read",
		"thread_read",
		json!({
			"kind":"attachment","id":attachment["id"],"representation":"model_input"
		}),
	)]);
	b.script(&[(
		"text-read",
		"file_read",
		json!({
			"file_id":b.files[0]["file_id"],"representation":"text","max_bytes":512
		}),
	)]);
	complete(&b.f, run.id).await;
	assert!(
		b.requests.lock().unwrap().iter().any(|body| {
			let text = body.to_string();
			text.contains(&encoded) && text.contains("text-read") && text.contains(fact)
		}),
		"the main inference must see the previous image alongside the text result"
	);

	wait_for_closing_job(b.f.store.pool.fixture_driver(), run.id).await;
	let stored: Value = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("request"))
			.from(Alias::new("memory_closing_prefixes"))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(b.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let prefix = stored["body"].as_str().unwrap();
	assert!(prefix.contains("observe"));
	assert!(!prefix.contains(&encoded) && !prefix.contains("image_url"));

	b.responses.lock().unwrap().push_back(json!({
		"role":"assistant","content":json!({"facts":[],"more":false}).to_string(),
		"when_request_contains":["eligible_tool_results"]
	}));
	aidash_server::semantic::worker::sweep(&b.f.store)
		.await
		.unwrap();
	let extraction = b
		.requests
		.lock()
		.unwrap()
		.iter()
		.find(|body| body.to_string().contains("eligible_tool_results"))
		.expect("closing extraction request")
		.to_string();
	assert!(
		extraction.contains("image-read")
			&& extraction.contains("text-read")
			&& extraction.contains(fact)
	);
	assert!(!extraction.contains(&encoded) && !extraction.contains("image_url"));
	b.close().await;
}

#[rstest::rstest]
#[case::native_deliverable(false)]
#[case::external_result_summary(true)]
#[tokio::test]
async fn completed_run_queues_learning_for_a_tool_result_that_never_offloaded(
	#[case] used_external_tool: bool,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	let fact = "The calibration threshold for Kestrel is 37 millivolts.";
	let deliverable_fact = "Kestrel must be recalibrated in room B16.";
	let b = Batching::with_files(runtime, scripted_model, 1, &[fact.to_owned()]).await;
	let task = b.f.store.task(&TEST_FIXTURE, b.task).await.unwrap();
	let duty = b.enable_hosted_memory(task.thread_id).await;

	let run = b.delegate(b.task).await;
	let pool = b.f.store.pool.fixture_driver();
	if used_external_tool {
		// Reproduce a previous Plugin MCP round whose Journal text is absent.
		// Only the durable invocation can identify the completion's provenance.
		sqlx::query(
			"INSERT INTO invocations (idempotency_key, tenant, run_id, tool, input, status, result, replay_safe) \
			 VALUES ($1, 'acme', $2, 'mcp.round', $3, 'COMPLETED', $4, true)",
		)
		.bind(format!("{}:plugin-read:round:0", run.id))
		.bind(run.id)
		.bind(json!({"call":{"name":"plugin_read"}}))
		.bind(json!({"outcome":"complete","data":{"text":deliverable_fact}}))
		.execute(pool)
		.await
		.unwrap();
	}
	b.script(&[(
		"small-read",
		"file_read",
		json!({"file_id":b.files[0]["file_id"],"representation":"text","max_bytes":512}),
	)]);
	b.responses.lock().unwrap().push_back(json!({
		"role":"assistant",
		"content":deliverable_fact,
		"when_request_contains":["small-read"]
	}));
	complete(&b.f, run.id).await;
	let finished = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	let (_, _, read) = tool_events(&finished)
		.into_iter()
		.find(|(id, _, _)| id == "small-read")
		.expect("the Run retained the read result");
	assert_eq!(read["content"], fact, "{read}");

	let completion: String = sqlx::query_scalar(
		"SELECT content FROM messages WHERE run_id = $1 AND completion IS NOT NULL",
	)
	.bind(run.id)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(completion, deliverable_fact);
	let read_seq: i64 = sqlx::query_scalar(
		"SELECT seq FROM run_context_events WHERE run_id = $1 AND event->'call'->>'id' = 'small-read'",
	)
	.bind(run.id)
	.fetch_one(pool)
	.await
	.unwrap();
	let closing = wait_for_closing_job(pool, run.id).await;
	assert_eq!(closing["duty"]["duty"], json!(duty));
	assert!(
		closing["ranges"]
			.as_array()
			.unwrap()
			.iter()
			.any(|range| (range["from_seq"].as_i64().unwrap()
				..=range["through_seq"].as_i64().unwrap())
				.contains(&read_seq)),
		"{closing}"
	);
	let citation = json!({"from_seq":read_seq,"through_seq":read_seq});
	let closing_extraction = json!({
		"facts":[{
			"text":fact,"kind":"world","learning":"fact","occurred":null,
			"entities":[],"evidence":[citation]
		}],
		"more":false
	});
	let thread_fact = "The inspection interval for Kestrel is eleven months.";
	let message = post_memory_source(&b, &b.token, task.thread_id, thread_fact).await;
	let source_extraction = json!({
		"facts":[{
			"text":thread_fact,"kind":"world","learning":"fact","occurred":null,
			"entities":[],"evidence":[0]
		}],
		"causal":[]
	});
	let deliverable = json!({
		"facts":[{
			"text":deliverable_fact,"kind":"world","learning":"fact","occurred":null,
			"entities":[],"evidence":[0]
		}],
		"causal":[]
	});
	for (extraction, conditions) in [
		(closing_extraction, json!(["eligible_tool_results"])),
		(source_extraction, json!([thread_fact])),
		(deliverable, json!(["versioned_source mode", run.task_id])),
	] {
		b.responses.lock().unwrap().push_back(json!({
			"role":"assistant",
			"content":extraction.to_string(),
			"when_request_contains":conditions
		}));
	}
	aidash_server::semantic::worker::sweep(&b.f.store)
		.await
		.unwrap();
	let documents: Vec<(String,String,String,Value,Value)>=sqlx::query_as(
        "SELECT d.body, s.status, j.extraction_outcome, d.metadata, v.metadata FROM memory_documents d
         JOIN memory_document_versions v ON v.document_id=d.id AND v.revision=d.revision
         JOIN memory_document_sources ds ON ds.document_id=d.id AND ds.document_revision=d.revision
         JOIN memory_sources s ON s.id=ds.source_id AND s.source_revision=ds.source_revision
         JOIN run_context_journals j ON j.run_id=$1
         WHERE d.doc_kind='episode' AND s.source_kind='run' AND d.metadata->>'origin_run_id'=$1::uuid::text")
        .bind(run.id).fetch_all(pool).await.unwrap();
	assert_eq!(documents.len(), 1);
	let (body, status, outcome, metadata, snapshot) = &documents[0];
	assert!(body.contains(fact));
	assert_eq!(status, "complete");
	assert_eq!(outcome, status);
	let mut audited = metadata.clone();
	audited.as_object_mut().unwrap().remove("processed");
	assert_eq!(&audited, snapshot);
	assert_eq!(metadata["origin_case_id"], json!(task.thread_id));
	let evidence_count:i64=sqlx::query_scalar("SELECT count(DISTINCT metadata->>'origin_case_id') FROM memory_documents WHERE doc_kind='episode' AND metadata->>'origin_run_id'=$1").bind(run.id.to_string()).fetch_one(pool).await.unwrap();
	assert_eq!(evidence_count, 1);
	let (status, listed) = common::post(
		&b.app,
		&b.token,
		&format!("/api/threads/{}/memory/units/query", task.thread_id),
		json!({
			"provider":{"id":"aidash.memory","version":"1.0.0"},
			"bank":{"home":finished.home_node,"tenant":"acme","workspace":task.thread_id}
		}),
	)
	.await;
	assert_eq!(status, 200, "{listed}");
	let learned = listed["units"]
		.as_array()
		.unwrap()
		.iter()
		.find(|unit| unit["content"]["text"] == fact)
		.expect("the extracted fact is available in the Built-in Memory bank");
	assert_eq!(
		learned["content"]["evidence"],
		json!([{"kind":"journal_range","run_id":run.id,"from_seq":read_seq,"through_seq":read_seq}])
	);
	let from_message = listed["units"]
		.as_array()
		.unwrap()
		.iter()
		.find(|unit| unit["content"]["text"] == thread_fact)
		.expect("the Duty also learned the message posted after the Run's final inference");
	assert_eq!(from_message["content"]["evidence"][0]["kind"], "message");
	assert_eq!(from_message["content"]["evidence"][0]["id"], json!(message));
	let from_deliverable = listed["units"]
		.as_array()
		.unwrap()
		.iter()
		.find(|unit| unit["content"]["text"] == deliverable_fact);
	if used_external_tool {
		assert!(from_deliverable.is_none(), "{listed}");
		assert!(!b.requests.lock().unwrap().iter().any(|request| {
			let request = request.to_string();
			request.contains("versioned_source mode") && request.contains(deliverable_fact)
		}));
	} else {
		let unit = from_deliverable.expect("a native completion is eligible for learning");
		assert_eq!(unit["content"]["evidence"][0]["kind"], "deliverable");
	}

	// Submit a later correction in a different Thread. The earlier wording
	// matches more search terms, so merging the banks must preserve priority.
	let correction = if used_external_tool {
		None
	} else {
		let text = "Kestrel now stops at 42 mV.";
		let review = b
			.delegate(task_in_new_thread(&b, "Review Kestrel", "Check the latest reading.").await)
			.await;
		let (status, sent) = common::post(
			&b.app,
			&b.token,
			&format!("/api/executions/{}/message", review.id),
			json!({"content":text}),
		)
		.await;
		assert_eq!(status, 200, "{sent}");
		complete(&b.f, review.id).await;
		let message: Uuid = sqlx::query_scalar(
			"SELECT message_id FROM run_inputs WHERE run_id = $1 AND content = $2",
		)
		.bind(review.id)
		.bind(text)
		.fetch_one(pool)
		.await
		.unwrap();
		let extraction = json!({
			"facts":[{"text":text,"kind":"world","learning":"fact","occurred":null,"entities":[],"evidence":[0]}],
			"causal":[]
		});
		b.responses.lock().unwrap().push_back(json!({
			"role":"assistant", "content":extraction.to_string(),
			"when_request_contains":["versioned_source mode", text]
		}));
		// Wake the periodic scan without waiting for another full interval.
		sqlx::query("UPDATE memory_learning_enrollments SET next_scan = now() WHERE duty_id = $1")
			.bind(duty)
			.execute(pool)
			.await
			.unwrap();
		aidash_server::semantic::worker::sweep(&b.f.store)
			.await
			.unwrap();
		let (status, result) = common::post(
			&b.app,
			&b.token,
			&format!("/api/threads/{}/memory/units/query", review.thread_id),
			json!({
				"provider":{"id":"aidash.memory","version":"1.0.0"},
				"bank":{"home":review.home_node,"tenant":"acme","workspace":review.thread_id}
			}),
		)
		.await;
		assert_eq!(status, 200, "{result}");
		let unit = result["units"]
			.as_array()
			.unwrap()
			.iter()
			.find(|unit| unit["content"]["text"] == text)
			.expect("the Duty learned the authorized correction");
		assert_eq!(unit["content"]["evidence"][0]["kind"], "message");
		assert_eq!(unit["content"]["evidence"][0]["id"], json!(message));
		Some(serde_json::from_value::<Uuid>(unit["id"].clone()).unwrap())
	};

	let reader = b
		.delegate(
			task_in_new_thread(
				&b,
				"Kestrel calibration and inspection",
				"Retrieve the calibration threshold in millivolts and the inspection interval from memory.",
			)
			.await,
		)
		.await;
	// The channel post may have started a successor Run. Only the
	// designated reader should consume this scripted recall.
	b.responses.lock().unwrap().push_back(json!({
		"role":"assistant","content":null,
		"when_request_contains":["Retrieve the calibration threshold in millivolts"],
		"tool_calls":[{"id":"recall-kestrel","type":"function","function":{
			"name":"memory_recall",
			"arguments":json!({"text":"Kestrel","time":null,"kinds":[],"max_tokens":8192}).to_string()
		}}]
	}));
	complete(&b.f, reader.id).await;
	let reader = b.f.store.run(&TEST_FIXTURE, reader.id).await.unwrap();
	assert_ne!(reader.thread_id, task.thread_id);
	if let Some(correction) = correction {
		let original: Uuid = serde_json::from_value(learned["id"].clone()).unwrap();
		let start = start_recall_units(&reader);
		let corrected_at = start
			.iter()
			.position(|id| *id == correction)
			.expect("the next Run received the corrected value");
		let original_at = start
			.iter()
			.position(|id| *id == original)
			.expect("the original citation remains traceable");
		assert!(corrected_at < original_at, "{start:?}");
	}
	let (_, _, recalled) = tool_events(&reader)
		.into_iter()
		.find(|(id, _, _)| id == "recall-kestrel")
		.expect("the later Run read Built-in Memory");
	let recalled = recalled.to_string();
	for unit in [learned, from_message] {
		assert!(
			recalled.contains(unit["id"].as_str().unwrap()),
			"{recalled}"
		);
	}
	b.close().await;
}

/// Names as `gpt-6-luna` returned them in #2143: the entity's own name again,
/// spelling variants of it, a blank and one real alias.
fn unnormalized_entities() -> Value {
	json!([{
		"name":" Kestrel","category":"device",
		"aliases":["Kestrel","KESTREL ","","Common  Kestrel","common kestrel"]
	}])
}

/// A Run that read the Batching file and a message posted after it, both
/// waiting for Memory Extraction.
struct Unlearned {
	thread: Uuid,
	run: Run,
	read_seq: i64,
	message: Uuid,
}

const RUN_FACT: &str = "The calibration threshold for Kestrel is 37 millivolts.";
const MESSAGE_FACT: &str = "The inspection interval for Kestrel is eleven months.";

impl Unlearned {
	async fn new(b: &Batching) -> Self {
		let task = b.f.store.task(&TEST_FIXTURE, b.task).await.unwrap();
		b.enable_hosted_memory(task.thread_id).await;
		let run = b.delegate(b.task).await;
		let (read_seq, _) = read_and_close(b, run.id).await;
		let run = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
		let message = post_memory_source(b, &b.token, task.thread_id, MESSAGE_FACT).await;
		Self {
			thread: task.thread_id,
			run,
			read_seq,
			message,
		}
	}

	/// Script the answers to both extractions, each with one fact about
	/// `entities` and optionally one whose time range is inverted. `hold`
	/// keeps the answer of one extraction back until the gate is released.
	fn script(&self, b: &Batching, inverted: bool, hold: Option<Extraction>) {
		let facts = |text: &str, evidence: Value| {
			let mut facts = vec![json!({
				"text":text,"kind":"world","learning":"fact","occurred":null,
				"entities":unnormalized_entities(),"evidence":[evidence]
			})];
			if inverted {
				let mut fact = facts[0].clone();
				fact["text"] = json!("Kestrel was inspected backwards.");
				fact["occurred"] =
					json!({"start":"2026-01-02T00:00:00Z","end":"2026-01-01T00:00:00Z"});
				facts.push(fact);
			}
			facts
		};
		let citation = json!({"from_seq":self.read_seq,"through_seq":self.read_seq});
		for (extraction, answer, conditions) in [
			(
				Some(Extraction::Closing),
				json!({"facts":facts(RUN_FACT, citation),"more":false}),
				json!(["eligible_tool_results"]),
			),
			(
				Some(Extraction::VersionedSource),
				json!({"facts":facts(MESSAGE_FACT, json!(0)),"causal":[]}),
				json!(["versioned_source mode", MESSAGE_FACT]),
			),
			// The Run's Completion Message holds nothing to learn.
			(
				None,
				json!({"facts":[],"causal":[]}),
				json!(["versioned_source mode", self.run.task_id]),
			),
		] {
			let mut response = json!({
				"role":"assistant",
				"content":answer.to_string(),
				"when_request_contains":conditions
			});
			if hold.is_some() && hold == extraction {
				response["hold"] = json!(true);
			}
			b.responses.lock().unwrap().push_back(response);
		}
	}

	/// The id, state and dropped fact count of an extraction's job.
	async fn job(&self, pool: &sqlx::PgPool, extraction: Extraction) -> (Uuid, String, i32) {
		let source = match extraction {
			Extraction::Closing => self.run.id,
			Extraction::VersionedSource => self.message,
		};
		sqlx::query_as(
			"SELECT id, state, dropped_facts FROM memory_engine_jobs \
			 WHERE input->>'kind' = 'closing_run' AND input->>'run' = $1 \
			 OR input->>'kind' = 'versioned_source' AND input->'source'->>'id' = $1",
		)
		.bind(source.to_string())
		.fetch_one(pool)
		.await
		.unwrap()
	}

	/// The status of an extraction's source and the metadata of its Episode.
	async fn episode(
		&self,
		pool: &sqlx::PgPool,
		extraction: Extraction,
	) -> (String, Option<Value>) {
		let (kind, path, id) = match extraction {
			Extraction::Closing => ("run", ["origin", "origin_run_id"], self.run.id),
			Extraction::VersionedSource => ("message", ["source", "id"], self.message),
		};
		sqlx::query_as(
			"SELECT s.status, d.metadata FROM memory_sources s LEFT JOIN ( \
			 memory_document_sources ds JOIN memory_documents d ON d.id = ds.document_id \
			 AND d.revision = ds.document_revision AND d.doc_kind = 'episode' \
			 ) ON ds.source_id = s.id AND ds.source_revision = s.source_revision \
			 WHERE s.source_kind = $1 AND s.metadata #>> $2 = $3",
		)
		.bind(kind)
		.bind(path.map(str::to_owned).to_vec())
		.bind(id.to_string())
		.fetch_one(pool)
		.await
		.unwrap()
	}
}

/// The two callers of extraction admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Extraction {
	Closing,
	VersionedSource,
}

/// #2143: names the host can repair cost neither a fact nor the Episode. A
/// fact it cannot repair is dropped alone, logged with its reason, and leaves
/// the source `partial` without an Episode (ADR 0243).
#[rstest::rstest]
#[case::repairable_names(false)]
#[case::with_an_unrepairable_fact(true)]
#[tokio::test]
async fn unnormalized_entity_names_do_not_withhold_an_episode(
	#[case] inverted: bool,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	#[derive(Clone, Default)]
	struct Log(Arc<Mutex<Vec<u8>>>);
	impl std::io::Write for Log {
		fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().extend_from_slice(bytes);
			Ok(bytes.len())
		}
		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}
	// Arrange
	let b = Batching::with_files(runtime, scripted_model, 1, &[RUN_FACT.to_owned()]).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	let unlearned = Unlearned::new(&b).await;
	unlearned.script(&b, inverted, None);
	let log = Log::default();
	let writer = log.clone();
	let capture = tracing::subscriber::set_default(
		tracing_subscriber::fmt()
			.with_ansi(false)
			.with_env_filter("aidash_application::memory=debug")
			.with_writer(move || writer.clone())
			.finish(),
	);

	// Act
	aidash_server::semantic::worker::sweep(&b.f.store)
		.await
		.unwrap();
	drop(capture);

	// Assert
	let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
	let home = json!(unlearned.run.home_node);
	let units = bank_units(&b, unlearned.thread, &home).await;
	let mut texts: Vec<_> = units
		.iter()
		.map(|unit| unit["content"]["text"].as_str().unwrap())
		.collect();
	texts.sort();
	assert_eq!(texts, [RUN_FACT, MESSAGE_FACT]);
	for unit in &units {
		assert_eq!(
			unit["content"]["entities"],
			json!([{"name":"Kestrel","category":"device","aliases":["Common Kestrel"]}])
		);
	}
	for (extraction, mode) in [
		(Extraction::Closing, "mode=ClosingExtraction"),
		(Extraction::VersionedSource, "mode=VersionedSource"),
	] {
		let (_, state, dropped) = unlearned.job(&pool, extraction).await;
		assert_eq!((state.as_str(), dropped), ("complete", i32::from(inverted)));
		let (status, episode) = unlearned.episode(&pool, extraction).await;
		let logged = |text: &str| {
			log.lines()
				.any(|line| line.contains(mode) && line.contains(text))
		};
		assert!(
			logged("dropped_empty_aliases=1 deduped_aliases=3"),
			"{extraction:?}: {log}"
		);
		assert_eq!(
			logged("fact=1 reason=memory time range ends before it starts"),
			inverted,
			"{extraction:?}: {log}"
		);
		if inverted {
			assert_eq!(status, "partial", "{extraction:?}");
			assert!(episode.is_none(), "{extraction:?}: {episode:?}");
		} else {
			assert_eq!(status, "complete", "{extraction:?}");
			let episode = episode.expect("a complete source publishes its Episode");
			assert_eq!(episode["aliases"], json!(["Common Kestrel", "Kestrel"]));
			assert_eq!(episode["domain"], json!(["device"]));
		}
	}
	let log = log.to_lowercase();
	assert!(!log.contains("kestrel"), "names are Tenant memory: {log}");
	b.close().await;
}

/// #2143: a saved attempt keeps the names as the model wrote them, and a job
/// that lost its worker repairs them on replay without another model call.
#[rstest::rstest]
#[case::closing(Extraction::Closing)]
#[case::versioned_source(Extraction::VersionedSource)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_saved_attempt_with_unnormalized_entity_names_replays(
	#[case] extraction: Extraction,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	// Arrange
	let b = Batching::with_files(runtime, scripted_model, 1, &[RUN_FACT.to_owned()]).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	let unlearned = Unlearned::new(&b).await;
	unlearned.script(&b, false, Some(extraction));
	let (probe, fact) = match extraction {
		Extraction::Closing => ("eligible_tool_results", RUN_FACT),
		Extraction::VersionedSource => ("versioned_source mode", MESSAGE_FACT),
	};
	let calls = || {
		b.requests
			.lock()
			.unwrap()
			.iter()
			.map(Value::to_string)
			.filter(|request| request.contains(probe) && request.contains(fact))
			.count()
	};
	let store = b.f.store.clone();
	let sweep = tokio::spawn(async move { aidash_server::semantic::worker::sweep(&store).await });
	tokio::time::timeout(Duration::from_secs(60), b.gate.entered.notified())
		.await
		.expect("the extraction must call its model");
	let (job, state, _) = unlearned.job(&pool, extraction).await;
	assert_eq!(state, "running");
	// Another worker takes the job over while the model answers.
	sqlx::query("UPDATE memory_engine_jobs SET claim = $2 WHERE id = $1")
		.bind(job)
		.bind(Uuid::now_v7())
		.execute(&pool)
		.await
		.unwrap();
	b.gate.release.notify_one();
	sweep.await.unwrap().unwrap();
	assert_eq!(unlearned.job(&pool, extraction).await.1, "running");
	let saved: Vec<Value> = sqlx::query_scalar(
		"SELECT output FROM memory_model_attempts WHERE state = 'complete' \
		 AND output->'output'->'facts'->0->>'text' = $1",
	)
	.bind(fact)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(saved.len(), 1);
	assert_eq!(
		saved[0]["output"]["facts"][0]["entities"],
		unnormalized_entities()
	);
	let sent = calls();

	// Act
	sqlx::query("UPDATE memory_engine_jobs SET next_attempt = now() WHERE id = $1")
		.bind(job)
		.execute(&pool)
		.await
		.unwrap();
	aidash_server::semantic::worker::sweep(&b.f.store)
		.await
		.unwrap();

	// Assert
	assert_eq!(calls(), sent, "a replay sends no provider request");
	let (_, state, dropped) = unlearned.job(&pool, extraction).await;
	assert_eq!((state.as_str(), dropped), ("complete", 0));
	let (status, episode) = unlearned.episode(&pool, extraction).await;
	assert_eq!(status, "complete");
	assert_eq!(
		episode.expect("the replay publishes the Episode")["aliases"],
		json!(["Common Kestrel", "Kestrel"])
	);
	b.close().await;
}

/// The visible Units of a Thread's Built-in Memory bank, as the API lists them.
async fn bank_units(b: &Batching, thread: Uuid, home: &Value) -> Vec<Value> {
	let (status, listed) = common::post(
		&b.app,
		&b.token,
		&format!("/api/threads/{thread}/memory/units/query"),
		json!({
			"provider":{"id":"aidash.memory","version":"1.0.0"},
			"bank":{"home":home,"tenant":"acme","workspace":thread}
		}),
	)
	.await;
	assert_eq!(status, 200, "{listed}");
	listed["units"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|unit| unit["deleted"] != true && unit["stale"] != true)
		.cloned()
		.collect()
}

/// The sorted texts of the Units in a Thread's Built-in Memory bank.
async fn bank_texts(b: &Batching, thread: Uuid, home: &Value) -> Vec<String> {
	let mut texts: Vec<String> = bank_units(b, thread, home)
		.await
		.iter()
		.filter_map(|unit| unit["content"]["text"].as_str().map(str::to_owned))
		.collect();
	texts.sort();
	texts
}

/// A memory engine job's state and the claim that holds it.
async fn job_claim(pool: &sqlx::PgPool, job: Uuid) -> (String, Option<Uuid>) {
	sqlx::query_as("SELECT state, claim FROM memory_engine_jobs WHERE id = $1")
		.bind(job)
		.fetch_one(pool)
		.await
		.unwrap()
}

/// #2079. Hold both jobs inside Claimed::read, then let only B reach
/// MemoryModels::extract while A still owns its transaction.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dreaming_sweep_isolates_provider_dispatch_from_a_sibling_read(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	use reinhardt::query::{
		Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
	};
	async fn hold(
		pool: &aidash_server::database::native::Pool,
		thread: Uuid,
	) -> (aidash_server::database::native::Transaction, i32) {
		let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
		let pid = aidash_server::database::lock_order::scalar_one::<i32>(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Threads,
			vec![aidash_server::database::lock_order::LockKey::Uuid(thread)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			None,
			Query::select()
				.expr(Expr::cust("pg_backend_pid()"))
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.to_owned(),
		)
		.await
		.unwrap();
		(tx, pid)
	}
	async fn blocked(pool: &sqlx::PgPool, pid: i32) {
		let query = Query::select()
			.expr(Expr::value(1))
			.from("pg_stat_activity")
			.and_where(SimpleExpr::CustomWithExpr(
				"? = ANY(pg_blocking_pids(pid))".into(),
				vec![Expr::value(pid).into()],
			))
			.to_string(PostgresQueryBuilder);
		while sqlx::query(&query)
			.fetch_optional(pool)
			.await
			.unwrap()
			.is_none()
		{
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	}
	let b = Batching::new(runtime, scripted_model, 1).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	let thread = async |id| b.f.store.task(&TEST_FIXTURE, id).await.unwrap().thread_id;
	let a = thread(b.task).await;
	let second = thread(b.new_task().await).await;
	let stop = thread(b.new_task().await).await;
	let duty = b.enable_hosted_memory(a).await;
	let cursor: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COALESCE(MAX(sequence), 0)"))
			.from("events")
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	let scan = Query::update()
		.table("memory_learning_enrollments")
		.value("source_event_cursor", cursor)
		.value("next_scan", chrono::Utc::now())
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&scan).execute(&pool).await.unwrap();
	let first_text = "The alpha release uses the blue channel.";
	let second_text = "The beta release uses the green channel.";
	let first = post_memory_source(&b, &b.token, a, first_text).await;
	let other = post_memory_source(&b, &b.token, second, second_text).await;
	post_memory_source(&b, &b.token, stop, "End of discovery page.").await;

	// Interrupt discovery at the third source after both target enqueues
	// commit. The next sweep recovers the persisted jobs.
	let mut sweeps = tokio::task::JoinSet::new();
	let sweep = || {
		let store = b.f.store.clone();
		async move { aidash_server::semantic::worker::sweep(&store).await }
	};
	tokio::time::timeout(Duration::from_secs(60), async {
		let (gate, pid) = hold(&b.f.store.pool, stop).await;
		sweeps.spawn(sweep());
		blocked(&pool, pid).await;
		sweeps.shutdown().await;
		gate.rollback().await.unwrap();
		let jobs = Query::select()
			.columns(["id", "input"])
			.from("memory_engine_jobs")
			.and_where(Expr::col("state").eq("pending"))
			.to_string(PostgresQueryBuilder);
		let rows: Vec<(Uuid, Value)> = sqlx::query_as(&jobs).fetch_all(&pool).await.unwrap();
		let job = |source: Uuid| {
			rows.iter()
				.find(|(_, input)| input["source"]["id"] == json!(source))
				.unwrap_or_else(|| panic!("missing queued message {source}: {rows:?}"))
				.0
		};
		let a_job = job(first);
		let b_job = job(other);
		for text in [first_text, second_text] {
			b.responses.lock().unwrap().push_back(json!({
				"role":"assistant","content":json!({"facts":[],"causal":[]}).to_string(),
				"when_request_contains":["versioned_source mode",text]
			}));
		}
		let calls = |text: &str| {
			b.requests
				.lock()
				.unwrap()
				.iter()
				.filter(|request| {
					let body = request.to_string();
					body.contains("versioned_source mode") && body.contains(text)
				})
				.count()
		};
		let (a_lock, a_pid) = hold(&b.f.store.pool, a).await;
		let (b_lock, b_pid) = hold(&b.f.store.pool, second).await;
		sweeps.spawn(sweep());
		blocked(&pool, a_pid).await;
		blocked(&pool, b_pid).await;
		for id in [a_job, b_job] {
			assert_eq!(job_claim(&pool, id).await.0, "running");
		}
		b_lock.rollback().await.unwrap();
		while job_claim(&pool, b_job).await.0 == "running" {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		assert_eq!(job_claim(&pool, b_job).await.0, "complete");
		assert_eq!((calls(first_text), calls(second_text)), (0, 1));
		assert_eq!(job_claim(&pool, a_job).await.0, "running");
		a_lock.rollback().await.unwrap();
		sweeps.join_next().await.unwrap().unwrap().unwrap();
		assert_eq!(job_claim(&pool, a_job).await.0, "complete");
		assert_eq!((calls(first_text), calls(second_text)), (1, 1));
	})
	.await
	.expect("the independent dispatch and both settlements must finish");
	b.close().await;
}

/// #1823, ADR 0224: Closing Extraction holds no database transaction while
/// its model answers, so a Run step can lock the Run and its Thread
/// meanwhile. A worker that lost its claim during the call publishes nothing
/// more, and the next claimant replays the recorded answers without another
/// provider request or a duplicate Unit. If the Run moved on during the call,
/// the stale answer is not published: the job retries, and its next attempt
/// checks the Run again before any model call.
#[rstest::rstest]
#[case::claim_kept(false, false, false)]
#[case::claim_lost(true, false, false)]
#[case::claim_lost_after_a_published_part(true, true, false)]
#[case::run_changed(false, false, true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_extraction_calls_its_model_outside_any_transaction(
	#[case] lose_claim: bool,
	#[case] two_parts: bool,
	#[case] change_run: bool,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	let fact = "The calibration threshold for Kestrel is 37 millivolts.";
	let later = "Kestrel is calibrated against the reference cell.";
	let b = Batching::with_files(runtime, scripted_model, 1, &[fact.to_owned()]).await;
	let task = b.f.store.task(&TEST_FIXTURE, b.task).await.unwrap();
	b.enable_hosted_memory(task.thread_id).await;
	let run = b.delegate(b.task).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	b.script(&[(
		"small-read",
		"file_read",
		json!({"file_id":b.files[0]["file_id"],"representation":"text","max_bytes":512}),
	)]);
	complete(&b.f, run.id).await;
	let finished = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	let read_seq: i64 = sqlx::query_scalar(
		"SELECT seq FROM run_context_events WHERE run_id = $1 AND event->'call'->>'id' = 'small-read'",
	)
	.bind(run.id)
	.fetch_one(&pool)
	.await
	.unwrap();
	wait_for_closing_job(&pool, run.id).await;
	let parts: Vec<&str> = if two_parts {
		vec![fact, later]
	} else {
		vec![fact]
	};
	for (index, text) in parts.iter().enumerate() {
		let more = index + 1 < parts.len();
		let answer = json!({
			"facts":[{
				"text":text,"kind":"world","learning":"fact","occurred":null,"entities":[],
				"evidence":[{"from_seq":read_seq,"through_seq":read_seq}]
			}],
			"more":more
		});
		let mut response = json!({
			"role":"assistant",
			"content":answer.to_string(),
			"when_request_contains":["eligible_tool_results"]
		});
		if !more {
			response["hold"] = json!(true);
		}
		b.responses.lock().unwrap().push_back(response);
	}
	let extraction_requests = || {
		b.requests
			.lock()
			.unwrap()
			.iter()
			.filter(|request| request.to_string().contains("eligible_tool_results"))
			.count()
	};
	let home = json!(finished.home_node);
	let job: Uuid = sqlx::query_scalar(
		"SELECT id FROM memory_engine_jobs WHERE input->>'kind' = 'closing_run' AND input->>'run' = $1",
	)
	.bind(run.id.to_string())
	.fetch_one(&pool)
	.await
	.unwrap();
	let store = b.f.store.clone();
	let sweep = tokio::spawn(async move { aidash_server::semantic::worker::sweep(&store).await });
	tokio::time::timeout(Duration::from_secs(60), b.gate.entered.notified())
		.await
		.expect("Closing Extraction must call its model");

	// While the model answers, a Run step takes the locks it needs at once.
	let mut step = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::scalar_one::<i32>(
		&mut *step,
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			task.thread_id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		Some(aidash_server::database::lock_order::NonBlocking::Nowait),
		Query::select()
			.expr(reinhardt::query::Expr::value(1_i32))
			.from(reinhardt::query::Alias::new("threads"))
			.and_where(
				reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
					.eq(reinhardt::query::Expr::value(task.thread_id)),
			)
			.to_owned(),
	)
	.await
	.expect("the Thread row is free during the model call");
	aidash_server::database::lock_order::scalar_one::<i32>(
		&mut *step,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::Update,
		Some(aidash_server::database::lock_order::NonBlocking::Nowait),
		Query::select()
			.expr(reinhardt::query::Expr::value(1_i32))
			.from(reinhardt::query::Alias::new("task_executions"))
			.and_where(
				reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
					.eq(reinhardt::query::Expr::value(run.id)),
			)
			.to_owned(),
	)
	.await
	.expect("the Run row is free during the model call");
	step.rollback().await.unwrap();
	// A transaction held across the call would be idle for longer than the
	// check's 500 ms threshold by now.
	tokio::time::sleep(Duration::from_millis(700)).await;
	let idle: Vec<Option<String>> = sqlx::query_scalar(
		"SELECT application_name FROM pg_stat_activity WHERE datname = $1 \
		 AND state = 'idle in transaction' AND state_change < now() - interval '500 milliseconds'",
	)
	.bind(&b.schema)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert!(
		idle.is_empty(),
		"no transaction waits on the model: {idle:?}"
	);
	// A concurrent charge exhausts the covering Budget after admission.
	if !lose_claim && !change_run {
		use reinhardt::query::{Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
		let now = chrono::Utc::now();
		let budget = Query::insert()
			.into_table("budgets")
			.columns([
				"id",
				"tenant",
				"scope_kind",
				"scope_key",
				"period",
				"hard_limit_nanocredits",
				"on_hard_limit",
				"recipients",
				"revision",
				"created_at",
				"created_by",
				"updated_at",
			])
			.from_subquery(
				Query::select()
					.expr(Expr::value(Uuid::now_v7()))
					.expr(Expr::value("acme"))
					.expr(Expr::value("tenant"))
					.expr(Expr::value(""))
					.expr(Expr::value("monthly"))
					.expr(Expr::value(1_i64))
					.expr(Expr::value("stop"))
					.expr(Expr::value("{}"))
					.expr(Expr::value(1))
					.expr(Expr::value(now))
					.expr(Expr::value("alice"))
					.expr(Expr::value(now))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		sqlx::query(&budget).execute(&pool).await.unwrap();
		let spend = Query::insert()
			.into_table("budget_spend")
			.columns([
				"tenant",
				"day",
				"node",
				"root_subject",
				"duty_id",
				"spent_nanocredits",
				"unpriced_calls",
			])
			.from_subquery(
				Query::select()
					.expr(Expr::value("acme"))
					.expr(Expr::value(
						now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc(),
					))
					.expr(Expr::value("elsewhere"))
					.expr(Expr::value(""))
					.expr(Expr::value(Uuid::nil()))
					.expr(Expr::value(1_i64))
					.expr(Expr::value(0_i64))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		sqlx::query(&spend).execute(&pool).await.unwrap();
	}
	let taken_over = Uuid::now_v7();
	if lose_claim {
		// Another worker reclaimed the job, as after an expired claim.
		tokio::time::timeout(
			Duration::from_secs(10),
			sqlx::query(
				"UPDATE memory_engine_jobs SET claim = $2 WHERE id = $1 AND state = 'running'",
			)
			.bind(job)
			.bind(taken_over)
			.execute(&pool),
		)
		.await
		.expect("the job row is free during the model call")
		.unwrap();
	}
	if change_run {
		// The Run moved on while the model answered.
		let mut advance = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *advance,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						reinhardt::query::Alias::new("revision"),
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("revision"))
							.add(1_i64),
					)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(run.id)),
					);
			},
		)
		.await
		.unwrap();
		advance.commit().await.unwrap();
	}
	b.gate.release.notify_one();
	sweep.await.unwrap().unwrap();
	let mut all: Vec<String> = parts.iter().map(|text| (*text).to_owned()).collect();
	all.sort();
	if change_run {
		let state = || {
			let pool = pool.clone();
			async move {
				sqlx::query_as::<_, (String, Option<String>)>(
					"SELECT state, last_error FROM memory_engine_jobs WHERE id = $1",
				)
				.bind(job)
				.fetch_one(&pool)
				.await
				.unwrap()
			}
		};
		assert_eq!(
			state().await,
			(
				"pending".to_owned(),
				Some("sources_changed_during_call".to_owned())
			),
			"a stale answer is retried, not settled"
		);
		assert!(bank_texts(&b, task.thread_id, &home).await.is_empty());
		// The next attempt reads the Run again, finds it no longer the
		// revision the job was scheduled for, and stops before any call.
		let sent = extraction_requests();
		sqlx::query("UPDATE memory_engine_jobs SET next_attempt = now() WHERE id = $1")
			.bind(job)
			.execute(&pool)
			.await
			.unwrap();
		aidash_server::semantic::worker::sweep(&b.f.store)
			.await
			.unwrap();
		assert_eq!(extraction_requests(), sent);
		assert_eq!(state().await.0, "blocked");
		assert!(bank_texts(&b, task.thread_id, &home).await.is_empty());
		b.close().await;
		return;
	}
	if !lose_claim {
		assert_eq!(job_claim(&pool, job).await.0, "complete");
		assert_eq!(bank_texts(&b, task.thread_id, &home).await, all);
		b.close().await;
		return;
	}
	assert_eq!(
		job_claim(&pool, job).await,
		("running".to_owned(), Some(taken_over)),
		"a worker without the claim settles nothing"
	);
	// Only the part published while the claim was still held is in the bank.
	let published: Vec<String> = parts[..parts.len() - 1]
		.iter()
		.map(|text| (*text).to_owned())
		.collect();
	assert_eq!(bank_texts(&b, task.thread_id, &home).await, published);

	// The next claimant replays every recorded answer.
	let sent = extraction_requests();
	sqlx::query("UPDATE memory_engine_jobs SET next_attempt = now() WHERE id = $1")
		.bind(job)
		.execute(&pool)
		.await
		.unwrap();
	aidash_server::semantic::worker::sweep(&b.f.store)
		.await
		.unwrap();
	assert_eq!(
		extraction_requests(),
		sent,
		"a replay sends no provider request"
	);
	assert_eq!(job_claim(&pool, job).await.0, "complete");
	assert_eq!(
		bank_texts(&b, task.thread_id, &home).await,
		all,
		"each fact is published once"
	);
	b.close().await;
}

/// List one topic in the index of `scope`, resting on a source of its own.
/// Returns that source.
async fn list_topic(pool: &sqlx::PgPool, scope: &Value, slug: &str, title: &str) -> Uuid {
	use aidash_domain::memory::documents::{MemoryScope, PersonalOwner};
	let (mut node, mut owner, mut generation) = (None, (None, None), None);
	let kind = match serde_json::from_value(scope.clone()).unwrap() {
		MemoryScope::Tenant => "tenant",
		MemoryScope::Node(name) => {
			node = Some(name.to_string());
			"node"
		}
		MemoryScope::Personal(PersonalOwner::Subject(id)) => {
			owner = (Some("subject"), Some(id));
			"personal"
		}
		MemoryScope::Personal(PersonalOwner::Duty {
			duty_id,
			thread_generation,
		}) => {
			owner = (Some("duty"), Some(duty_id.to_string()));
			generation = Some(thread_generation);
			"personal"
		}
		other => panic!("unexpected scope {other:?}"),
	};
	let (index, source) = (Uuid::new_v4(), Uuid::new_v4());
	let path = format!("topics/{slug}.md");
	sqlx::query("INSERT INTO memory_documents(id,tenant,scope_kind,node,owner_kind,owner_id,thread_generation,virtual_path,doc_kind,title,body,maturity,verification,revision,revoked,metadata,created_at,updated_at) VALUES ($1,'acme',$2,$3,$4,$5,$6,'INDEX.md','index','Memory Index',$7,'episode','unverified',1,false,'{\"processed\":1}',now(),now())")
		.bind(index)
		.bind(kind)
		.bind(node)
		.bind(owner.0)
		.bind(owner.1)
		.bind(generation)
		.bind(format!("- [{title}]({path})\n"))
		.execute(pool)
		.await
		.unwrap();
	sqlx::query("INSERT INTO memory_sources(id,tenant,source_kind,source_key,source_revision,scope_kind,status,do_not_relearn,fence_epoch,metadata) VALUES ($1,'acme','run',$2,1,'personal','complete',false,0,'{}')")
		.bind(source)
		.bind(source.to_string())
		.execute(pool)
		.await
		.unwrap();
	sqlx::query("INSERT INTO memory_document_sources(id,tenant,document_id,document_revision,index_entry_key,source_id,source_revision) VALUES ($1,'acme',$2,1,$3,$4,1)")
		.bind(Uuid::new_v4())
		.bind(index)
		.bind(path)
		.bind(source)
		.execute(pool)
		.await
		.unwrap();
	source
}

/// What a deletion of the source leaves behind for its readers.
async fn delete_source(pool: &sqlx::PgPool, source: Uuid) {
	sqlx::query("UPDATE memory_sources SET do_not_relearn=true, status='revoked', revocation_kind='deletion' WHERE id=$1")
		.bind(source)
		.execute(pool)
		.await
		.unwrap();
}

/// Run one more memory sweep in which every waiting job is due.
async fn sweep_again(b: &Batching) {
	for due in [
		"UPDATE memory_engine_jobs SET next_attempt = now() WHERE state = 'pending'",
		"UPDATE memory_learning_enrollments SET next_scan = now()",
	] {
		sqlx::query(due)
			.execute(b.f.store.pool.fixture_driver())
			.await
			.unwrap();
	}
	aidash_server::semantic::worker::sweep(&b.f.store)
		.await
		.unwrap();
}

/// An extraction request names existing topics. When the source behind one is
/// withdrawn before publication, nothing of the answer may be published, and
/// the recorded answer may not be replayed either. When it is withdrawn before
/// the call is reserved, the request may not leave at all. A reservation that has
/// checked the source holds it, so the withdrawal comes after the reservation.
#[rstest::rstest]
#[case::before_the_call(Some("memory_model_operations"), 0)]
#[case::while_the_call_is_reserved(Some("memory_model_attempts"), 1)]
#[case::during_the_call(None, 1)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_answer_that_saw_a_withdrawn_hint_is_asked_for_again(
	#[case] reservation_waits_for: Option<&str>,
	#[case] sent: usize,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	let fact = "The calibration threshold for Kestrel is 37 millivolts.";
	let b = Batching::with_files(runtime, scripted_model, 1, &[fact.to_owned()]).await;
	let task = b.f.store.task(&TEST_FIXTURE, b.task).await.unwrap();
	b.enable_hosted_memory(task.thread_id).await;
	let run = b.delegate(b.task).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	let (seq, job) = read_and_close(&b, run.id).await;
	let home = json!(
		b.f.store
			.run(&TEST_FIXTURE, run.id)
			.await
			.unwrap()
			.home_node
	);
	let input: Value = sqlx::query_scalar("SELECT input FROM memory_engine_jobs WHERE id = $1")
		.bind(job)
		.fetch_one(&pool)
		.await
		.unwrap();
	let hinted = list_topic(
		&pool,
		&input["episode"]["origin"]["scope"],
		"project-osprey",
		"Project Osprey",
	)
	.await;
	let answer = |title: Option<&str>| {
		let mut answer = kestrel_facts(seq, &[fact]);
		let mut content: Value = serde_json::from_str(answer["content"].as_str().unwrap()).unwrap();
		content["topic_slug"] = json!(title.map(|_| "project-osprey"));
		content["title"] = json!(title);
		answer["content"] = json!(content.to_string());
		answer
	};
	let mut first = answer(Some("Project Osprey"));
	first["hold"] = json!(true);
	if sent == 1 {
		b.responses.lock().unwrap().push_back(first);
	}
	let requests = || -> Vec<String> {
		b.requests
			.lock()
			.unwrap()
			.iter()
			.map(Value::to_string)
			.filter(|request| request.contains("eligible_tool_results"))
			.collect()
	};
	let episodes = async || -> Vec<Value> {
		sqlx::query_scalar("SELECT metadata FROM memory_documents WHERE doc_kind = 'episode' AND metadata->>'origin_run_id' = $1")
			.bind(run.id.to_string())
			.fetch_all(&pool)
			.await
			.unwrap()
			.into_iter()
			.filter(|metadata: &Value| metadata["action"] == "run")
			.collect()
	};
	// Maintenance comes first in a sweep and would stop at the same tables.
	{
		let mut tx = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::MemoryBankSettings,
			vec![aidash_server::database::lock_order::LockKey::All],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update.value_expr(
					reinhardt::query::Alias::new("next_maintenance"),
					reinhardt::query::Expr::cust("now() + interval '1 hour'"),
				);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	// The job has its hints when it reserves the call, and stops there. It checks
	// them between the writes to the two tables.
	let mut reservation = pool.begin().await.unwrap();
	let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
		.fetch_one(&mut *reservation)
		.await
		.unwrap();
	if let Some(table) = reservation_waits_for {
		sqlx::query(&format!("LOCK TABLE {table} IN SHARE MODE"))
			.execute(&mut *reservation)
			.await
			.unwrap();
	}
	let store = b.f.store.clone();
	let sweep = tokio::spawn(async move { aidash_server::semantic::worker::sweep(&store).await });
	tokio::time::timeout(Duration::from_secs(60), async {
		if reservation_waits_for.is_none() {
			b.gate.entered.notified().await;
			return;
		}
		while !sqlx::query_scalar::<_, bool>(
			"SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
		)
		.bind(pid)
		.fetch_one(&pool)
		.await
		.unwrap()
		{
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("Closing Extraction must reserve and call its model");
	assert_eq!(
		requests().len(),
		usize::from(reservation_waits_for.is_none())
	);
	let mut withdrawal = tokio::spawn({
		let pool = pool.clone();
		async move { delete_source(&pool, hinted).await }
	});
	let checked = reservation_waits_for == Some("memory_model_attempts");
	if checked {
		assert!(
			tokio::time::timeout(Duration::from_secs(1), &mut withdrawal)
				.await
				.is_err(),
			"the reservation holds the source that it has checked"
		);
		reservation.rollback().await.unwrap();
		tokio::time::timeout(Duration::from_secs(60), b.gate.entered.notified())
			.await
			.expect("the reserved call is sent");
		withdrawal.await.unwrap();
	} else {
		withdrawal.await.unwrap();
		reservation.rollback().await.unwrap();
	}
	assert!(
		requests()
			.iter()
			.all(|request| request.contains("project-osprey"))
	);
	b.gate.release.notify_one();
	sweep.await.unwrap().unwrap();
	assert_eq!(requests().len(), sent, "a withdrawn hint is never sent");
	let settled: (String, Option<String>) =
		sqlx::query_as("SELECT state, last_error FROM memory_engine_jobs WHERE id = $1")
			.bind(job)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(
		settled,
		(
			"pending".to_owned(),
			Some("sources_changed_during_call".to_owned())
		)
	);
	assert!(episodes().await.is_empty());
	assert!(
		!bank_texts(&b, task.thread_id, &home)
			.await
			.contains(&fact.to_owned())
	);

	b.responses.lock().unwrap().push_back(answer(None));
	sweep_again(&b).await;
	assert_eq!(job_claim(&pool, job).await.0, "complete");
	let requests = requests();
	assert_eq!(
		requests.len(),
		sent + 1,
		"the recorded answer is not replayed"
	);
	assert!(!requests[sent].contains("project-osprey"));
	let episodes = episodes().await;
	assert_eq!(episodes.len(), 1);
	assert!(
		!episodes[0].to_string().to_lowercase().contains("osprey"),
		"{}",
		episodes[0]
	);
	b.close().await;
}

/// Parts of one source answer in separate jobs. A part that was stored earlier
/// also has to answer again once a hint that it saw was withdrawn.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stored_part_that_saw_a_withdrawn_hint_answers_again(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	let b = Batching::new(runtime, scripted_model, 1).await;
	let thread =
		b.f.store
			.task(&TEST_FIXTURE, b.task)
			.await
			.unwrap()
			.thread_id;
	b.enable_hosted_memory(thread).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	let answer = |facts: &[&str], title: Option<&str>, seen: &str| {
		let facts: Vec<Value> = facts
			.iter()
			.map(|text| {
				json!({
					"text":text,"kind":"world","learning":"fact","occurred":null,
					"entities":[],"evidence":[0]
				})
			})
			.collect();
		json!({
			"role":"assistant",
			"content":json!({
				"facts":facts,"causal":[],"title":title,"topic_slug":title.map(|_| "project-osprey")
			})
			.to_string(),
			"when_request_contains":["versioned_source mode",seen]
		})
	};
	let jobs = async |source: Uuid| -> Vec<(String, Value)> {
		sqlx::query_as(
			"SELECT state, input FROM memory_engine_jobs WHERE input->'source'->>'id' = $1 \
			 ORDER BY (input->>'part')::int",
		)
		.bind(source.to_string())
		.fetch_all(&pool)
		.await
		.unwrap()
	};
	// A first message only shows which index the jobs of this Thread use.
	let probe = post_memory_source(&b, &b.token, thread, "Nothing to keep.").await;
	b.responses
		.lock()
		.unwrap()
		.push_back(answer(&[], None, "Nothing to keep."));
	sweep_again(&b).await;
	let scope = jobs(probe).await[0].1["episode"]["origin"]["scope"].clone();
	let hinted = list_topic(&pool, &scope, "project-osprey", "Project Osprey").await;

	let (one, two) = (
		"Kestrel is calibrated in May.",
		"Kestrel is inspected in June.",
	);
	let reworded = "Kestrel gets its calibration in May.";
	let units = async || -> Vec<String> {
		sqlx::query_scalar(
			"SELECT text FROM memory_units WHERE NOT deleted AND text LIKE 'Kestrel%' ORDER BY text",
		)
		.fetch_all(&pool)
		.await
		.unwrap()
	};
	let text = format!("{one}{}{two}", ".".repeat(17_000));
	let mut second = answer(&[two], None, two);
	second["hold"] = json!(true);
	b.responses
		.lock()
		.unwrap()
		.extend([answer(&[one], Some("Project Osprey"), one), second]);
	let source = post_memory_source(&b, &b.token, thread, &text).await;
	let sweep = {
		sqlx::query("UPDATE memory_learning_enrollments SET next_scan = now()")
			.execute(&pool)
			.await
			.unwrap();
		let store = b.f.store.clone();
		tokio::spawn(async move { aidash_server::semantic::worker::sweep(&store).await })
	};
	tokio::time::timeout(Duration::from_secs(60), async {
		b.gate.entered.notified().await;
		while jobs(source).await[0].0 != "complete" {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the first part is stored while the second one is still away");
	delete_source(&pool, hinted).await;
	b.gate.release.notify_one();
	sweep.await.unwrap().unwrap();
	let states = |jobs: Vec<(String, Value)>| -> Vec<String> {
		jobs.into_iter().map(|(state, _)| state).collect()
	};
	assert_eq!(states(jobs(source).await), ["complete", "pending"]);
	assert!(units().await.is_empty(), "no answer is authorized yet");

	// The second part would finish the source, but the first one is stale.
	b.responses
		.lock()
		.unwrap()
		.push_back(answer(&[two], None, two));
	sweep_again(&b).await;
	assert_eq!(states(jobs(source).await), ["pending", "complete"]);
	b.responses
		.lock()
		.unwrap()
		.push_back(answer(&[reworded], None, one));
	sweep_again(&b).await;
	assert_eq!(states(jobs(source).await), ["complete", "complete"]);
	assert_eq!(units().await, [reworded, two]);
	let published: Vec<(String, Value)> = sqlx::query_as(
		"SELECT d.body, d.metadata FROM memory_documents d \
		 JOIN memory_document_sources s ON s.document_id = d.id \
		 JOIN memory_sources m ON m.id = s.source_id \
		 WHERE d.doc_kind = 'episode' AND m.metadata->'source'->>'id' = $1",
	)
	.bind(source.to_string())
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(published.len(), 1);
	let (body, metadata) = &published[0];
	assert!(body.contains(reworded) && body.contains(two), "{body}");
	assert!(!body.contains(one), "{body}");
	assert!(!metadata.to_string().to_lowercase().contains("osprey"));
	b.close().await;
}

/// Complete `run` after one read of the Batching file and wait for its
/// Closing Extraction job. Returns the read's Journal position and the job.
async fn read_and_close(b: &Batching, run: Uuid) -> (i64, Uuid) {
	let pool = b.f.store.pool.fixture_driver().clone();
	b.script(&[(
		"small-read",
		"file_read",
		json!({"file_id":b.files[0]["file_id"],"representation":"text","max_bytes":512}),
	)]);
	complete(&b.f, run).await;
	let read_seq: i64 = sqlx::query_scalar(
		"SELECT seq FROM run_context_events WHERE run_id = $1 AND event->'call'->>'id' = 'small-read'",
	)
	.bind(run)
	.fetch_one(&pool)
	.await
	.unwrap();
	wait_for_closing_job(&pool, run).await;
	let job: Uuid = sqlx::query_scalar(
		"SELECT id FROM memory_engine_jobs WHERE input->>'kind' = 'closing_run' AND input->>'run' = $1",
	)
	.bind(run.to_string())
	.fetch_one(&pool)
	.await
	.unwrap();
	(read_seq, job)
}

/// A Closing Extraction answer with `facts` about Kestrel, cited at `seq`.
/// The shared entity puts every such fact in one Observation group.
fn kestrel_facts(seq: i64, facts: &[&str]) -> Value {
	let facts: Vec<Value> = facts
		.iter()
		.map(|text| {
			json!({
				"text":text,"kind":"world","learning":"fact","occurred":null,
				"entities":[{"name":"Kestrel","category":"device"}],
				"evidence":[{"from_seq":seq,"through_seq":seq}]
			})
		})
		.collect();
	json!({
		"role":"assistant",
		"content":json!({"facts":facts,"more":false}).to_string(),
		"when_request_contains":["eligible_tool_results"]
	})
}

/// A derivation answer: the Observation of `sources`, citing each exactly.
fn kestrel_observation(sources: &[&Value], hold: bool) -> Value {
	let evidence: Vec<Value> = sources
		.iter()
		.map(
			|unit| json!({"kind":"unit","bank":unit["bank"],"id":unit["id"],"revision":unit["revision"]}),
		)
		.collect();
	let content = json!({
		"mental_model":null,"text":"Kestrel calibration notes.","kind":"observation",
		"learning":"fact","verification":"unverified","occurred":null,
		"entities":[{"name":"Kestrel","category":"device"}],"evidence":evidence,"links":[]
	});
	let mut response = json!({
		"role":"assistant",
		"content":content.to_string(),
		"when_request_contains":["unverified typed Content observation"]
	});
	if hold {
		response["hold"] = json!(true);
	}
	response
}

/// The Unit IDs each visible Observation in the bank cites, sorted.
async fn observation_groups(b: &Batching, thread: Uuid, home: &Value) -> Vec<Vec<String>> {
	let mut groups: Vec<Vec<String>> = bank_units(b, thread, home)
		.await
		.iter()
		.filter(|unit| unit["content"]["kind"] == "observation")
		.map(|unit| {
			let mut ids: Vec<String> = unit["content"]["evidence"]
				.as_array()
				.unwrap()
				.iter()
				.map(|proof| proof["id"].as_str().unwrap().to_owned())
				.collect();
			ids.sort();
			ids
		})
		.collect();
	groups.sort();
	groups
}

/// #1823, ADR 0224: two consolidation jobs in one Thread no longer run under
/// one Thread lock from read to publish. While the first waits for its
/// derivation model, a later Run learns a third fact and its job publishes
/// the Observation of all three. The first job's group, read before the
/// call, is no longer complete. It must not narrow that Observation or add a
/// second one: it reads the bank again and finds the group consolidated.
#[rstest::rstest]
#[case::larger_group(false, false)]
#[case::corrected_neighbor(true, false)]
#[case::reclaimed_during_call(true, true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_consolidation_that_waited_on_its_model_rechecks_the_group(
	#[case] correct_neighbor: bool,
	#[case] reclaim: bool,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	// Arrange
	let facts = [
		"Kestrel's calibration threshold is 37 millivolts.",
		"Kestrel is calibrated against the reference cell.",
		"Kestrel is recalibrated every Monday.",
	];
	let b = Batching::with_files(runtime, scripted_model, 1, &[facts[0].to_owned()]).await;
	let task = b.f.store.task(&TEST_FIXTURE, b.task).await.unwrap();
	b.enable_hosted_memory(task.thread_id).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	// Both Runs finish while the bank is empty, so neither recalls anything.
	// The child Task's Run goes first: a finished Root Task takes no child.
	let later = task_in_thread(&b, task.thread_id, "Kestrel", "Read the notes").await;
	let later = b.delegate(later).await;
	let (later_seq, later_job) = read_and_close(&b, later.id).await;
	let first = b.delegate(b.task).await;
	let (first_seq, _) = read_and_close(&b, first.id).await;
	let postpone = |job: Uuid| {
		sqlx::query(
			"UPDATE memory_engine_jobs SET next_attempt = now() + interval '1 hour' WHERE id = $1",
		)
		.bind(job)
		.execute(&pool)
	};
	let due = |job: Uuid| {
		sqlx::query("UPDATE memory_engine_jobs SET next_attempt = now() WHERE id = $1")
			.bind(job)
			.execute(&pool)
	};
	postpone(later_job).await.unwrap();
	b.responses
		.lock()
		.unwrap()
		.push_back(kestrel_facts(first_seq, &facts[..2]));
	aidash_server::semantic::worker::sweep(&b.f.store)
		.await
		.unwrap();
	let home = json!(
		b.f.store
			.run(&TEST_FIXTURE, first.id)
			.await
			.unwrap()
			.home_node
	);
	let units = bank_units(&b, task.thread_id, &home).await;
	let unit = |text: &str| {
		units
			.iter()
			.find(|unit| unit["content"]["text"] == text)
			.unwrap_or_else(|| panic!("{text} is learned: {units:?}"))
			.clone()
	};
	let (one, two) = (unit(facts[0]), unit(facts[1]));
	let observation_job = |unit: &Value| {
		sqlx::query_scalar::<_, Uuid>(
			"SELECT id FROM memory_engine_jobs WHERE kind = 'observation' AND input->'source'->>'id' = $1",
		)
		.bind(unit["id"].as_str().unwrap().to_owned())
		.fetch_one(&pool)
	};
	let (waiting, other) = (
		observation_job(&one).await.unwrap(),
		observation_job(&two).await.unwrap(),
	);
	postpone(other).await.unwrap();
	b.responses
		.lock()
		.unwrap()
		.push_back(kestrel_observation(&[&one, &two], true));

	// Act: the first job asks for the Observation of the two facts it read.
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
	};
	let bank_id: Uuid = sqlx::query_scalar(
		&Query::select()
			.column("bank_id")
			.from("memory_engine_jobs")
			.and_where(Expr::col("id").eq(Expr::value(waiting)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&pool)
	.await
	.unwrap();
	let lock_tx = async |table: &'static str, id: Uuid, nowait: bool| {
		let resource = match table {
			"threads" => aidash_server::database::lock_order::LockResource::Threads,
			"memory_banks" => aidash_server::database::lock_order::LockResource::MemoryBanks,
			"memory_units" => aidash_server::database::lock_order::LockResource::MemoryUnits,
			other => panic!("unexpected lock table: {other}"),
		};
		let mut tx = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let pid = aidash_server::database::lock_order::scalar_one::<i32>(
			&mut *tx,
			resource,
			vec![aidash_server::database::lock_order::LockKey::Uuid(id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			nowait.then_some(aidash_server::database::lock_order::NonBlocking::Nowait),
			Query::select()
				.expr(Expr::cust("pg_backend_pid()"))
				.from(table)
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_owned(),
		)
		.await;
		pid.map(|pid| (tx, pid))
	};
	let writer = if correct_neighbor {
		None
	} else {
		Some(lock_tx("threads", task.thread_id, false).await.unwrap())
	};
	let store = b.f.store.clone();
	let sweep = tokio::spawn(async move { aidash_server::semantic::worker::sweep(&store).await });
	if let Some((mut writer, pid)) = writer {
		// Wait for the reader to queue behind this writer before updating the bank.
		let blocked = Query::select()
			.expr(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from("pg_stat_activity")
					.and_where(SimpleExpr::CustomWithExpr(
						"? = ANY(pg_blocking_pids(pid))".into(),
						vec![Expr::value(pid).into()],
					))
					.to_owned(),
			))
			.to_string(PostgresQueryBuilder);
		tokio::time::timeout(Duration::from_secs(30), async {
			while !sqlx::query_scalar::<_, bool>(&blocked)
				.fetch_one(&pool)
				.await
				.unwrap()
			{
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("Observation reader must wait for the Thread writer");
		assert_eq!(job_claim(&pool, waiting).await.0, "running");
		assert_eq!(
			aidash_server::database::lock_order::execute_update_for_mode(
				&mut *writer,
				aidash_server::database::lock_order::LockResource::MemoryBanks,
				vec![aidash_server::database::lock_order::LockKey::Uuid(bank_id)],
				aidash_server::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value_expr("revision", Expr::col("revision").add(1_i64))
						.and_where(Expr::col("id").eq(Expr::value(bank_id)));
				},
			)
			.await
			.expect("same-bank writer must finish without 40P01"),
			1
		);
		writer.commit().await.unwrap();
	}
	tokio::time::timeout(Duration::from_secs(60), b.gate.entered.notified())
		.await
		.expect("the first consolidation job must ask its derivation model");
	for (table, id) in [("threads", task.thread_id), ("memory_banks", bank_id)] {
		let (probe, _) = lock_tx(table, id, true)
			.await
			.expect("both locks must be free during provider I/O");
		probe.rollback().await.unwrap();
	}
	if correct_neighbor {
		let neighbor: Uuid = serde_json::from_value(two["id"].clone()).unwrap();
		// A correction preserves the source Run and advances its origin
		// revision with the Unit. Publication checks this exact pair.
		let correct = async |mut tx: aidash_server::database::native::Transaction| {
			use aidash_server::database::lock_order::{
				LockKey, LockMode, LockResource, execute_update_for_mode,
			};
			for (resource, key, id) in [
				(LockResource::MemoryBanks, "id", bank_id),
				(LockResource::MemoryUnits, "id", neighbor),
				(LockResource::MemoryUnitOrigins, "unit_id", neighbor),
			] {
				let changed = execute_update_for_mode(
					&mut *tx,
					resource,
					vec![LockKey::Uuid(id)],
					LockMode::NoKeyUpdate,
					true,
					|update| {
						update
							.value_expr("revision", Expr::col("revision").add(1_i64))
							.and_where(Expr::col(key).eq(Expr::value(id)));
						if resource == LockResource::MemoryUnits {
							update.value_expr(
								"text",
								Expr::value("Kestrel is calibrated against the backup cell."),
							);
						}
					},
				)
				.await
				.unwrap();
				assert_eq!(changed, 1);
			}
			tx.commit().await.unwrap();
		};
		correct(b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap()).await;
		let derivations = || {
			b.requests
				.lock()
				.unwrap()
				.iter()
				.filter(|request| {
					request
						.to_string()
						.contains("unverified typed Content observation")
				})
				.count()
		};
		let last_error = Query::select()
			.column("last_error")
			.from("memory_engine_jobs")
			.and_where(Expr::col("id").eq(Expr::value(waiting)))
			.to_string(PostgresQueryBuilder);
		if reclaim {
			// Reclaim A while its paid call is outstanding. B sees the correction.
			due(waiting).await.unwrap();
			aidash_server::semantic::worker::sweep(&b.f.store)
				.await
				.unwrap();
			assert_eq!(derivations(), 1);
			assert_eq!(
				sqlx::query_scalar::<_, String>(&last_error)
					.fetch_one(&pool)
					.await
					.unwrap(),
				"model_call_pending"
			);
		}
		b.gate.release.notify_one();
		sweep.await.unwrap().unwrap();
		assert_eq!(job_claim(&pool, waiting).await.0, "pending");
		assert!(
			observation_groups(&b, task.thread_id, &home)
				.await
				.is_empty()
		);
		let corrected = bank_units(&b, task.thread_id, &home)
			.await
			.into_iter()
			.find(|unit| unit["id"] == two["id"])
			.unwrap();
		assert_ne!(corrected["revision"], two["revision"]);
		b.responses
			.lock()
			.unwrap()
			.push_back(kestrel_observation(&[&one, &corrected], reclaim));
		due(waiting).await.unwrap();
		if reclaim {
			let store = b.f.store.clone();
			let second =
				tokio::spawn(async move { aidash_server::semantic::worker::sweep(&store).await });
			tokio::time::timeout(Duration::from_secs(60), b.gate.entered.notified())
				.await
				.expect("B must ask for its own answer after A settles");
			assert_eq!(derivations(), 2);
			let (edit, _) = lock_tx("threads", task.thread_id, true).await.unwrap();
			correct(edit).await;
			b.gate.release.notify_one();
			second.await.unwrap().unwrap();
			assert!(
				observation_groups(&b, task.thread_id, &home)
					.await
					.is_empty()
			);
			// Revive only the job, leaving both paid attempts in the model ledger.
			let revive = Query::update()
				.table("memory_engine_jobs")
				.value("state", "pending")
				.value("attempts", 0)
				.and_where(Expr::col("id").eq(Expr::value(waiting)))
				.to_string(PostgresQueryBuilder);
			sqlx::query(&revive).execute(&pool).await.unwrap();
			due(waiting).await.unwrap();
			aidash_server::semantic::worker::sweep(&b.f.store)
				.await
				.unwrap();
			assert_eq!(
				derivations(),
				2,
				"a third digest cannot reset the outage limit"
			);
			assert_eq!(job_claim(&pool, waiting).await.0, "failed");
			assert_eq!(
				sqlx::query_scalar::<_, String>(&last_error)
					.fetch_one(&pool)
					.await
					.unwrap(),
				"invalid_or_exhausted_work"
			);
			b.close().await;
			return;
		}
		aidash_server::semantic::worker::sweep(&b.f.store)
			.await
			.unwrap();
		assert_eq!(derivations(), 2);
		assert_eq!(job_claim(&pool, waiting).await.0, "complete");
		let observations = bank_units(&b, task.thread_id, &home)
			.await
			.into_iter()
			.filter(|unit| unit["content"]["kind"] == "observation")
			.collect::<Vec<_>>();
		assert_eq!(observations.len(), 1);
		assert!(
			observations[0]["content"]["evidence"]
				.as_array()
				.unwrap()
				.iter()
				.any(|e| e["id"] == corrected["id"] && e["revision"] == corrected["revision"])
		);
		b.close().await;
		return;
	}
	// Meanwhile the later Run learns a third fact, and its own job publishes
	// the Observation of all three.
	due(later_job).await.unwrap();
	b.responses
		.lock()
		.unwrap()
		.push_back(kestrel_facts(later_seq, &facts[2..]));
	tokio::time::timeout(
		Duration::from_secs(60),
		aidash_server::semantic::worker::sweep(&b.f.store),
	)
	.await
	.expect("the later Closing Extraction is not blocked by the waiting job")
	.unwrap();
	let three = bank_units(&b, task.thread_id, &home)
		.await
		.into_iter()
		.find(|unit| unit["content"]["text"] == facts[2])
		.expect("the later Run learned the third fact");
	b.responses
		.lock()
		.unwrap()
		.push_back(kestrel_observation(&[&one, &two, &three], false));
	tokio::time::timeout(
		Duration::from_secs(60),
		aidash_server::semantic::worker::sweep(&b.f.store),
	)
	.await
	.expect("the third fact's consolidation is not blocked by the waiting job")
	.unwrap();
	let mut all: Vec<String> = [&one, &two, &three]
		.iter()
		.map(|unit| unit["id"].as_str().unwrap().to_owned())
		.collect();
	all.sort();
	assert_eq!(
		observation_groups(&b, task.thread_id, &home).await,
		vec![all.clone()]
	);
	b.gate.release.notify_one();
	sweep.await.unwrap().unwrap();

	// Assert: the first job published nothing and goes back to pending.
	let settled: (String, Option<String>) =
		sqlx::query_as("SELECT state, last_error FROM memory_engine_jobs WHERE id = $1")
			.bind(waiting)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(
		settled,
		(
			"pending".to_owned(),
			Some("sources_changed_during_call".to_owned())
		)
	);
	assert_eq!(
		observation_groups(&b, task.thread_id, &home).await,
		vec![all.clone()],
		"the waiting job neither narrowed nor duplicated the Observation"
	);
	// Its next attempt reads the whole group and needs no model call.
	let derivations = || {
		b.requests
			.lock()
			.unwrap()
			.iter()
			.filter(|request| {
				request
					.to_string()
					.contains("unverified typed Content observation")
			})
			.count()
	};
	let asked = derivations();
	due(waiting).await.unwrap();
	due(other).await.unwrap();
	aidash_server::semantic::worker::sweep(&b.f.store)
		.await
		.unwrap();
	assert_eq!(derivations(), asked);
	for job in [waiting, other] {
		assert_eq!(job_claim(&pool, job).await.0, "complete");
	}
	assert_eq!(
		observation_groups(&b, task.thread_id, &home).await,
		vec![all]
	);
	b.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn memory_duty_learns_a_drive_publication_without_a_run_and_follows_deletion(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	let b = Batching::new(runtime, scripted_model, 1).await;
	let task = b.f.store.task(&TEST_FIXTURE, b.task).await.unwrap();
	let duty = b.enable_hosted_memory(task.thread_id).await;
	let (status, body) = common::get(&b.app, &b.token, &format!("/api/duties/{duty}")).await;
	assert_eq!(status, 200, "{body}");
	let thread: Uuid = serde_json::from_value(body["duty"]["thread_id"].clone()).unwrap();
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let drive_path = format!("/api/nodes/{node}/drive");
	let fact = "The standby duration for Sandpiper is 23 minutes.";
	let upload = common::tus_upload(
		&b.app,
		&b.token,
		"timing.txt",
		"text/plain",
		fact.as_bytes(),
	)
	.await;
	let (status, published) = common::post(
		&b.app,
		&b.token,
		&format!("{drive_path}/uploads"),
		json!({"upload_id":upload,"path":"timing.txt","base_version":"new","index":false}),
	)
	.await;
	assert_eq!(status, 200, "{published}");
	assert_eq!(published["status"], "published", "{published}");
	assert!(b.f.store.runs(&TEST_FIXTURE).await.unwrap().is_empty());

	let extraction = json!({
		"facts":[{
			"text":fact,"kind":"world","learning":"fact","occurred":null,
			"entities":[],"evidence":[0]
		}],
		"causal":[]
	});
	b.responses.lock().unwrap().push_back(json!({
		"role":"assistant",
		"when_request_contains":["versioned_source mode",fact],
		"content":extraction.to_string()
	}));
	// Use the Cell's worker certificate for the entire discovery and dispatch,
	// including the requester check and persistence of the discovery cursors.
	let worker_pool = sqlx::PgPool::connect(&common::with_login(&b.url, "aidash_worker"))
		.await
		.unwrap();
	let mut worker = Store::from_pool(worker_pool, b.f.store.deployment.clone())
		.await
		.unwrap()
		.with_cache_salt(b.f.store.cache_salt.clone());
	worker = aidash_server::semantic::services::memory_recovery::attach(
		worker,
		b.root.path().join("recovery"),
	)
	.await
	.unwrap();
	worker.capabilities = b.f.store.capabilities.clone();
	worker.keyless = b.f.store.keyless.clone();
	{
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};
		let pool = b.f.store.pool.fixture_driver();
		let retire = Query::insert()
			.into_table(Alias::new("cell_node_copies"))
			.columns(["tenant", "node", "move_key", "phase"])
			.values_panic(["acme", node.as_str(), "moved", "retired"])
			.to_string(PostgresQueryBuilder);
		sqlx::query(&retire).execute(pool).await.unwrap();
		let next_scan = Query::select()
			.column(Alias::new("next_scan"))
			.from(Alias::new("memory_learning_enrollments"))
			.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
			.to_string(PostgresQueryBuilder);
		let scheduled =
			|| sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>(&next_scan).fetch_one(pool);
		let due = scheduled().await.unwrap();
		aidash_server::semantic::worker::sweep(&worker)
			.await
			.unwrap();
		assert_eq!(
			scheduled().await.unwrap(),
			due,
			"a retired copy must not claim the Duty"
		);
		let restore = Query::delete()
			.from_table(Alias::new("cell_node_copies"))
			.and_where(Expr::col("node").eq(node.as_str()))
			.to_string(PostgresQueryBuilder);
		sqlx::query(&restore).execute(pool).await.unwrap();
	}
	aidash_server::semantic::worker::sweep(&worker)
		.await
		.unwrap();
	worker.control_pool.close().await;
	worker.pool.close().await;
	let list_path = format!("/api/threads/{thread}/memory/units/query");
	let bank = json!({
		"provider":{"id":"aidash.memory","version":"1.0.0"},
		"bank":{"home":b.f.config.deployment.node(node).to_string(),"tenant":"acme","workspace":thread}
	});
	let (status, listed) = common::post(&b.app, &b.token, &list_path, bank.clone()).await;
	assert_eq!(status, 200, "{listed}");
	let fact_unit = listed["units"]
		.as_array()
		.unwrap()
		.iter()
		.find(|unit| unit["content"]["text"] == fact)
		.expect("the Drive fact is available without any originating Run");
	let source = &fact_unit["content"]["evidence"][0];
	assert_eq!(source["kind"], "drive_file", "{source}");
	assert_eq!(source["file"]["drive_id"], published["version"]["drive_id"]);
	assert_eq!(source["file"]["version"], published["version"]["version"]);
	assert!(b.f.store.runs(&TEST_FIXTURE).await.unwrap().is_empty());

	// Model usage and Unit admission are durable before the worker settles a
	// claim. Recreate that crash boundary and let the normal sweep reclaim it.
	let pool = b.f.store.pool.fixture_driver();
	let synthesized = || {
		sqlx::query_scalar::<_,i64>("SELECT count(*) FROM memory_documents WHERE doc_kind='topic' AND NOT revoked AND position($1 in body)>0").bind(fact).fetch_one(pool)
	};
	assert_eq!(synthesized().await.unwrap(), 1);
	let (job,): (Uuid,) = sqlx::query_as(
		"UPDATE memory_engine_jobs SET state = 'running', next_attempt = now() \
		 WHERE input->>'kind' = 'versioned_source' AND input->'source'->>'kind' = 'drive_file' \
		 AND state = 'complete' RETURNING id",
	)
	.fetch_one(pool)
	.await
	.unwrap();
	// Consolidation is a separate model operation. Leave it pending while
	// observing the charge for this extraction retry.
	sqlx::query("UPDATE memory_engine_jobs SET next_attempt = now() + interval '1 hour' WHERE kind = 'observation'")
		.execute(pool)
		.await
		.unwrap();
	let charges = || {
		sqlx::query_as::<_, (i64, i64)>(
			"SELECT coalesce(sum(spent_nanocredits), 0)::bigint, coalesce(sum(unpriced_calls), 0)::bigint \
			 FROM budget_spend WHERE duty_id = $1",
		)
		.bind(duty)
		.fetch_one(pool)
	};
	let charged = charges().await.unwrap();
	assert!(charged.0 > 0 || charged.1 > 0, "{charged:?}");
	let request_count = b.requests.lock().unwrap().len();
	aidash_server::semantic::worker::sweep(&b.f.store)
		.await
		.unwrap();
	let retried: (String, i32) =
		sqlx::query_as("SELECT state, attempts FROM memory_engine_jobs WHERE id = $1")
			.bind(job)
			.fetch_one(pool)
			.await
			.unwrap();
	assert_eq!(retried, ("complete".into(), 2));
	assert_eq!(b.requests.lock().unwrap().len(), request_count);
	assert_eq!(charges().await.unwrap(), charged);
	let (status, replayed) = common::post(&b.app, &b.token, &list_path, bank.clone()).await;
	assert_eq!(status, 200, "{replayed}");
	assert_eq!(replayed["units"], listed["units"]);

	let mut policy = common::policy(b.f.config.deployment.as_str());
	policy["subjects"]["reader"] = json!({"kind":"user"});
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"hide-dutys-thread-from-reader","effect":"deny",
		"subjects":{"ids":["reader"]},"actions":["thread.read"],
		"resources":{"kinds":["thread"],"ids":[thread]}
	}));
	common::replace_policy(&b.f.store, "acme", policy).await;
	let reader = common::subject_credential(&b.f.store, "acme", "reader").await;
	let (status, private_thread) =
		common::get(&b.app, &reader, &format!("/api/threads/{thread}")).await;
	assert!(matches!(status, 403 | 404), "{private_thread}");
	let (status, shared) = common::post(&b.app, &reader, &list_path, bank.clone()).await;
	assert_eq!(status, 200, "{shared}");
	assert!(
		shared["units"]
			.as_array()
			.unwrap()
			.iter()
			.any(|unit| unit["id"] == fact_unit["id"]),
		"{shared}"
	);

	let (status, trashed) = common::post(
		&b.app,
		&b.token,
		&drive_path,
		json!({"action":"trash","path":"timing.txt","base_version":published["version"]["version"]}),
	)
	.await;
	assert_eq!(status, 200, "{trashed}");
	assert_eq!(trashed["status"], "published", "{trashed}");
	assert_eq!(
		synthesized().await.unwrap(),
		0,
		"a deletion must hide the topic before another worker sweep"
	);
	let (status, after) = common::post(&b.app, &b.token, &list_path, bank).await;
	assert_eq!(status, 200, "{after}");
	assert!(
		after["units"]
			.as_array()
			.unwrap()
			.iter()
			.all(|unit| unit["id"] != fact_unit["id"]),
		"{after}"
	);
	b.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn explicit_memory_tools_apply_node_and_source_authority_to_another_persons_memory(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	use aidash_domain::nodes::NodeName;
	let b = Batching::new(runtime, scripted_model, 2).await;
	let home = NodeName::derived("acme");
	let (status, sibling) = common::administer_node(
		&b.f,
		"acme",
		"/api/tenants/acme/nodes",
		json!({"label":"Sibling"}),
	)
	.await;
	assert_eq!(status, 201, "{sibling}");
	let sibling = NodeName::parse(sibling["name"].as_str().unwrap()).unwrap();
	let mut entry =
		b.f.registry
			.get(
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				"research",
				AGENT_VERSION,
			)
			.await
			.unwrap();
	let source_model = entry.config["model"].clone();
	let mut dependencies = vec![source_model];
	if let Some(bindings) = entry.config["bindings"].as_array() {
		dependencies.extend(bindings.iter().filter_map(|binding| {
			let target = binding.get("target")?;
			Some(
				json!({"id": target.get("id")?.clone(), "version": target.get("version")?.clone()}),
			)
		}));
	}
	dependencies.push(json!({"id":"research","version":AGENT_VERSION}));
	// A new Node already carries Deployment-scoped approvals copied at its
	// creation, while Node-scoped bootstrap approvals (such as http@1.0.0) stay
	// on home only. Approve every missing dependency on each Node at its
	// current revision before approving research@1.0.2 Deployment-wide.
	for node in [&home, &sibling] {
		let (status, catalog) = common::get(
			&b.app,
			&b.token,
			&format!("/api/authorization/acme/catalog?node={node}"),
		)
		.await;
		assert_eq!(status, 200, "{catalog}");
		for dependency in &dependencies {
			let current = catalog.as_array().unwrap().iter().find(|approval| {
				approval["entry_id"] == dependency["id"]
					&& approval["entry_version"] == dependency["version"]
			});
			if current.is_some_and(|approval| approval["enabled"] == true) {
				continue;
			}
			let revision = current.map_or(json!(0), |approval| approval["revision"].clone());
			let (status, approved) = common::post(
				&b.app,
				&b.token,
				"/api/authorization/acme/catalog",
				json!({"node":node,"entry":dependency,"expected_revision":revision,"enabled":true}),
			)
			.await;
			assert_eq!(status, 200, "{approved}");
		}
	}
	let reader_version = "1.0.2";
	entry.version = reader_version.into();
	entry.binding_normalization = None;
	for name in ["memory_repl", "memory_semantic_search"] {
		entry.config["bindings"].as_array_mut().unwrap().push(json!({
			"kind":"tool","alias":name,"narrow":{},
			"target":{"registry_deployment":b.f.config.deployment,"id":format!("aidash.{name}"),"version":"1.0.0"}
		}));
	}
	let (status, registered) = common::post(&b.app, &b.token, "/api/registry", json!(entry)).await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = common::post(
		&b.app, &b.token, "/api/authorization/acme/catalog",
		json!({"node":home,"entry":{"id":"research","version":reader_version},"expected_revision":0,"enabled":true}),
	).await;
	assert_eq!(status, 200, "{approved}");

	let mut policy = common::policy(b.f.config.deployment.as_str());
	policy["subjects"]["bob"] = json!({"kind":"user"});
	for node in [&home, &sibling] {
		policy["subjects"][aidash_server::domain::qualified_agent(
			&b.f.config.deployment.node(node.clone()),
			"research",
			AGENT_VERSION,
		)] = json!({"kind":"agent","node":node});
	}

	policy["subjects"][aidash_server::domain::qualified_agent(
		&b.f.config.deployment.node(home.clone()),
		"research",
		reader_version,
	)] = json!({"kind":"agent","node":home});
	common::replace_policy(&b.f.store, "acme", policy.clone()).await;
	let bob = common::subject_credential(&b.f.store, "acme", "bob").await;
	b.f.store.keyless.permit_origin_of(&b.provider.url).unwrap();
	b.f.store
		.keyless
		.declare_hosted_origin_of(&b.provider.url)
		.unwrap();
	let actor = aidash_server::authorization::Authorization {
		pool: b.f.store.pool.clone(),
	}
	.authenticate(&b.token)
	.await
	.unwrap();
	let provider = json!({"id":"aidash.memory","version":"1.0.0"});
	// These readable banks exceed the query's model-call allowance with Bob's bank.
	// Each has no matching source and should require no embedding.
	for _ in 0..4 {
		let (status, opened) = common::post(
			&b.app,
			&b.token,
			"/api/threads",
			json!({"title":"Unrelated memory","request":"Unrelated memory","target_kind":"node","target":{"id":home,"version":"1"}}),
		)
		.await;
		assert_eq!(status, 200, "{opened}");
		let thread: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
		let bank = json!({"home":b.f.config.deployment.node(home.clone()),"tenant":"acme","workspace":thread});
		let (status, configured) = common::post(
			&b.app,
			&b.token,
			&format!("/api/threads/{thread}/memory/operate"),
			json!({
				"operation_id":Uuid::now_v7(),"provider":provider,"bank":bank,
				"action":{"action":"configure_bank","expected_revision":0}
			}),
		)
		.await;
		assert_eq!(status, 200, "{configured}");
	}

	let shared_text = "I prefer weekly incident digests on Friday.";
	let sibling_text = "The Sibling Node archives incident digests every Monday.";
	let mut sources = Vec::new();
	let mut duties = Vec::new();
	for (node, title, text, learning, start_duty) in [
		(&home, "Shared preference", shared_text, "preference", true),
		(
			&home,
			"Restricted source",
			"The restricted digest password is violet.",
			"fact",
			false,
		),
		(&sibling, "Sibling source", sibling_text, "fact", true),
	] {
		let (status, opened) = common::post(
			&b.app,
			&bob,
			"/api/threads",
			json!({"title":title,"request":title,"target_kind":"node","target":{"id":node,"version":"1"}}),
		)
		.await;
		assert_eq!(status, 200, "{opened}");
		let thread: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
		if start_duty {
			duties.push(b.enable_hosted_memory(thread).await);
		}
		let bank = json!({"home":b.f.config.deployment.node(node.clone()),"tenant":"acme","workspace":thread});
		let (status, configured) = common::post(&b.app, &b.token, &format!("/api/threads/{thread}/memory/operate"), json!({
			"operation_id":Uuid::now_v7(),"provider":provider,"bank":bank,"action":{"action":"configure_bank","expected_revision":0}
		})).await;
		assert_eq!(status, 200, "{configured}");
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| aidash_server::semantic::service::configure(outside, &b.f.store, &actor, thread, serde_json::from_value(json!({
			"expected_revision":0,"spec":{
				"embedding":{"provider":"openai_compatible","endpoint":format!("{}/v1", b.provider.url),"model":"fixture","model_version":"1","dimensions":3},
				"vector":{"provider":"postgres","endpoint":"local"},"enabled":true,"auto_context":false,
				"max_sources":64,"max_results":4,"max_result_tokens":8192,"max_input_bytes":16384
			}
		})).unwrap()).await)).await.unwrap();
		let extraction = json!({
			"facts":[{"text":text,"kind":"world","learning":learning,"occurred":null,"entities":[],"evidence":[0]}],
			"causal":[]
		});
		b.responses.lock().unwrap().push_back(json!({
			"role":"assistant",
			"content":extraction.to_string(),
			"when_request_contains":["versioned_source mode",text]
		}));
		let message = post_memory_source(&b, &bob, thread, text).await;
		sources.push((thread, message, bank));
	}
	let pool = b.f.store.pool.fixture_driver();
	sqlx::query("UPDATE memory_learning_enrollments SET next_scan = now() WHERE duty_id = ANY($1)")
		.bind(&duties)
		.execute(pool)
		.await
		.unwrap();
	let learned = tokio::time::timeout(Duration::from_secs(15), async {
		loop {
			aidash_server::semantic::worker::sweep(&b.f.store)
				.await
				.unwrap();
			let mut units = Vec::new();
			for (thread, message, bank) in &sources {
				let (status, rows) = common::post(
					&b.app,
					&b.token,
					&format!("/api/threads/{thread}/memory/units/query"),
					json!({"provider":provider,"bank":bank}),
				)
				.await;
				assert_eq!(status, 200, "{rows}");
				if let Some(unit) = rows["units"].as_array().unwrap().iter().find(|unit| {
					unit["content"]["evidence"]
						.as_array()
						.unwrap()
						.iter()
						.any(|source| source["kind"] == "message" && source["id"] == json!(message))
				}) {
					units.push((
						*thread,
						serde_json::from_value::<Uuid>(unit["id"].clone()).unwrap(),
					));
				}
			}
			if units.len() == sources.len() {
				let ready: i64 = sqlx::query_scalar(
					"SELECT count(*) FROM semantic_entries WHERE id = ANY($1) AND state = 'READY'",
				)
				.bind(units.iter().map(|(_, id)| *id).collect::<Vec<_>>())
				.fetch_one(pool)
				.await
				.unwrap();
				if ready == units.len() as i64 {
					break units;
				}
			}
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("all three learned source messages must have real vector projections");
	let [
		(shared_thread, shared),
		(private_thread, _),
		(sibling_thread, remote),
	] = learned.as_slice()
	else {
		unreachable!("the fixture publishes three sources");
	};
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"restricted-thread","effect":"deny","subjects":{"ids":["alice"]},
		"actions":["thread.read"],"resources":{"kinds":["thread"],"ids":[private_thread]}
	}));
	common::replace_policy(&b.f.store, "acme", policy).await;
	let reader = b
		.delegate_as(
			task_in_new_thread(
				&b,
				"Incident digests",
				"Inspect incident digest preferences.",
			)
			.await,
			reader_version,
		)
		.await;
	let cases = [
		(
			"current",
			None,
			json!({"user":"bob","role":"author"}),
			Some(shared),
		),
		(
			"restricted",
			None,
			json!({"thread":private_thread,"user":"bob","role":"author"}),
			None,
		),
		(
			"other-author",
			None,
			json!({"thread":shared_thread,"user":"alice","role":"author"}),
			None,
		),
		(
			"sibling",
			Some(&sibling),
			json!({"thread":sibling_thread,"user":"bob","role":"author"}),
			Some(remote),
		),
		(
			"implicit-node",
			None,
			json!({"thread":sibling_thread,"user":"bob","role":"author"}),
			None,
		),
	];
	let mut expected = Vec::new();
	for (label, node, source, unit) in cases {
		let repl = format!("repl-{label}");
		let semantic = format!("semantic-{label}");
		b.script(&[
			(
				&repl,
				"memory_repl",
				json!({"node":node,"source":source,"code":"list()","max_tokens":8192}),
			),
			(
				&semantic,
				"memory_semantic_search",
				json!({"node":node,"source":source,"text":"cadence","max_tokens":8192}),
			),
		]);
		expected.extend([(repl, unit), (semantic, unit)]);
	}
	complete(&b.f, reader.id).await;
	let completed = b.f.store.run(&TEST_FIXTURE, reader.id).await.unwrap();
	assert!(
		!start_recall_units(&completed).contains(shared),
		"Bob's preference is not automatic for Alice"
	);
	let results = tool_events(&completed);
	for (label, unit) in expected {
		let (_, _, result) = results
			.iter()
			.find(|(id, _, _)| id == &label)
			.unwrap_or_else(|| panic!("missing tool receipt {label}: {results:?}"));
		assert_eq!(result["result"], "recall", "{label}: {result}");
		if let Some(unit) = unit {
			assert_eq!(result["value"]["status"], "ready", "{label}: {result}");
			let ids: Vec<_> = result["value"]["units"]
				.as_array()
				.unwrap()
				.iter()
				.map(|unit| unit["id"].clone())
				.collect();
			assert_eq!(ids, [json!(unit)], "{label}: {result}");
		} else {
			assert_eq!(result["value"]["status"], "empty", "{label}: {result}");
		}
	}
	b.close().await;
}

/// Post through the normal Thread API and look up the committed source identity.
async fn post_memory_source(b: &Batching, token: &str, thread: Uuid, content: &str) -> Uuid {
	let path = format!("/api/threads/{thread}");
	let nonce = Uuid::now_v7();
	let (status, posted) = common::post(
		&b.app,
		token,
		&format!("{path}/channel-messages"),
		json!({"content":content,"idempotency_key":nonce}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	assert_eq!(posted["message"]["content"], content, "{posted}");

	let (status, snapshot) = common::get(&b.app, token, &path).await;
	assert_eq!(status, 200, "{snapshot}");
	let suffix = format!(":{nonce}");
	let mut matches = snapshot["messages"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|message| {
			message["idempotency_key"]
				.as_str()
				.is_some_and(|key| key.ends_with(&suffix))
		});
	let source = matches
		.next()
		.expect("the Thread snapshot contains the committed source");
	assert!(matches.next().is_none(), "the source send key is unique");
	assert_eq!(source["content"], content);
	assert_eq!(source["thread_id"], json!(thread));
	assert_eq!(source["id"], posted["message"]["id"]);
	serde_json::from_value(source["id"].clone()).unwrap()
}

/// Leave the Root Task active for subsequent recall Tasks in the same Thread.
async fn learn_under_root(b: &Batching, root: Uuid) -> Run {
	let task = b.f.store.task(&TEST_FIXTURE, root).await.unwrap();
	let child = task_in_thread(b, task.thread_id, &task.title, &task.description).await;
	b.delegate(child).await
}

/// Create a task in a fresh Thread and return its id.
async fn task_in_new_thread(b: &Batching, title: &str, description: &str) -> Uuid {
	let (status, opened) = common::post(
		&b.app,
		&b.token,
		"/api/threads",
		json!({"title":title,"request":description,"target_kind":"node",
			"target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	serde_json::from_value(opened["task"]["id"].clone()).unwrap()
}

async fn task_in_thread(b: &Batching, thread: Uuid, title: &str, description: &str) -> Uuid {
	let snapshot = b.f.store.snapshot(&TEST_FIXTURE, thread).await.unwrap();
	let root = snapshot
		.tasks
		.iter()
		.find(|task| task.parent_id.is_none())
		.expect("the Node conversation has a Root Task");
	let (status, task) = common::post(
		&b.app,
		&b.token,
		&format!("/api/threads/{thread}/tasks"),
		json!({"title":title,"description":description,"parent_id":root.id}),
	)
	.await;
	assert_eq!(status, 200, "{task}");
	serde_json::from_value(task["id"].clone()).unwrap()
}

/// The Unit identities Run-start recall put into a Run's context.
fn start_recall_units(run: &Run) -> Vec<Uuid> {
	run.context
		.history
		.iter()
		.filter_map(|entry| match &entry.event {
			ContextEvent::MemoryRecall { sources, .. } => Some(sources),
			_ => None,
		})
		.flatten()
		.filter_map(|source| match source {
			aidash_domain::memory::Evidence::Unit { id, .. } => Some(*id),
			_ => None,
		})
		.collect()
}

/// Have `run` add each of `facts` to its built-in memory through the model's
/// `memory_mutate`, citing the Run's first Journal event, and finish the Run.
async fn learn(b: &Batching, run: &Run, facts: &[&str], probe: &str) -> Vec<Uuid> {
	let pool = b.f.store.pool.fixture_driver().clone();
	b.script(&[(
		"probe",
		"memory_recall",
		json!({"text":probe,"time":null,"kinds":[],"max_tokens":8192}),
	)]);
	let worker = Harness {
		federation: b.f.clone(),
	};
	while b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap().phase() != RunPhase::ToolCall {
		assert!(worker.worker_once().await.unwrap());
	}
	assert!(worker.worker_once().await.unwrap());
	let seq: i64 = sqlx::query_scalar("SELECT min(seq) FROM run_context_events WHERE run_id = $1")
		.bind(run.id)
		.fetch_one(&pool)
		.await
		.unwrap();
	let units: Vec<Uuid> = facts.iter().map(|_| Uuid::now_v7()).collect();
	let changes: Vec<_> = facts
		.iter()
		.zip(&units)
		.map(|(fact, id)| aidash_domain::memory::Change::Add {
			id: *id,
			content: aidash_domain::memory::Content {
				mental_model: None,
				text: (*fact).into(),
				kind: aidash_domain::memory::Kind::World,
				learning: aidash_domain::memory::Learning::Fact,
				verification: aidash_domain::memory::Verification::Recorded,
				occurred: None,
				entities: vec![],
				evidence: vec![aidash_domain::memory::Evidence::JournalRange {
					run_id: run.id,
					from_seq: seq as u64,
					through_seq: seq as u64,
				}],
				links: vec![],
			},
		})
		.collect();
	b.script(&[("learn", "memory_mutate", json!({"changes":changes}))]);
	complete(&b.f, run.id).await;
	let learned: i64 =
		sqlx::query_scalar("SELECT count(*) FROM memory_units WHERE id = ANY($1) AND NOT deleted")
			.bind(&units)
			.fetch_one(&pool)
			.await
			.unwrap();
	assert_eq!(
		learned as usize,
		facts.len(),
		"the Run must have learned every fact"
	);
	units
}

/// #852 decision 8: a Unit a Run recalled at start is deleted mid-Run (as
/// eviction, correction or reconciliation would do). The Run goes on, and
/// later inferences still carry the other short facts selected within the
/// 1024-byte budget.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recalled_builtin_unit_leaving_the_bank_does_not_stop_the_run(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(4)
				.thread_stack_size(16 * 1024 * 1024)
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
					// Arrange: a fact learned in the Thread, recalled by a new Run.
					let b = Batching::new(runtime, scripted_model, 1).await;
					let pool = b.f.store.pool.fixture_driver().clone();
					let gone = "The staging deploy key rotates every quarter.";
					let source = learn_under_root(&b, b.task).await;
					let retained = [
						"The staging deploy key is held in the vault.",
						"本番デプロイは金曜に禁止。",
					];
					let oversized: Vec<_> = (1..=8)
						.map(|audit| {
							format!(
								"Staging deploy key audit recorded {audit}: {}",
								"鍵".repeat(310)
							)
						})
						.collect();
					let mut facts = vec![gone, retained[0], retained[1]];
					facts.extend(oversized.iter().map(String::as_str));
					let units = learn(&b, &source, &facts, "staging deploy key").await;
					let reader = b
						.delegate(
							task_in_thread(
								&b,
								source.thread_id,
								"Staging deploy key audit recorded",
								"本番デプロイの手順を確認してください。",
							)
							.await,
						)
						.await;
					let before = b.requests.lock().unwrap().len();
					b.script(&[(
						"before",
						"file_search",
						json!({"query":"absent","mode":"literal","scope":"references"}),
					)]);
					let worker = Harness {
						federation: b.f.clone(),
					};
					while b
						.f
						.store
						.run(&TEST_FIXTURE, reader.id)
						.await
						.unwrap()
						.phase() != RunPhase::ToolCall
					{
						assert!(worker.worker_once().await.unwrap());
					}
					assert!(worker.worker_once().await.unwrap());
					let state = b.f.store.run(&TEST_FIXTURE, reader.id).await.unwrap();
					let recalled = start_recall_units(&state);
					assert_eq!(
						recalled.len(),
						3,
						"start recall must hold all three short facts"
					);
					assert!(units[..3].iter().all(|unit| recalled.contains(unit)));
					assert!(
						units[3..].iter().all(|unit| !recalled.contains(unit)),
						"the eight higher-ranked oversized facts must be skipped"
					);
					let request = b.requests.lock().unwrap()[before].clone();
					let context = common::captured_context(&request);
					let recall = &context["snapshot"]["memory_recall"];
					assert_eq!(recall["status"], "ready", "{recall}");
					let recall_json = recall.to_string();
					assert!(recall_json.len() <= 1024, "{recall}");
					for fact in [gone, retained[0], retained[1]] {
						assert!(recall_json.contains(fact), "{recall}");
					}

					// Act: the first fact leaves the bank, then the Run uses a tool, whose
					// result never carries memory text.
					let mut drop_fact = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
					aidash_server::database::lock_order::execute_update_for_mode(
						&mut *drop_fact,
						aidash_server::database::lock_order::LockResource::MemoryUnits,
						vec![aidash_server::database::lock_order::LockKey::Uuid(units[0])],
						aidash_server::database::lock_order::LockMode::NoKeyUpdate,
						true,
						|update| {
							update
								.value(reinhardt::query::Alias::new("deleted"), true)
								.and_where(
									reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
										.eq(reinhardt::query::Expr::value(units[0])),
								);
						},
					)
					.await
					.unwrap();
					drop_fact.commit().await.unwrap();
					let seen = b.requests.lock().unwrap().len();
					b.script(&[(
						"after",
						"file_search",
						json!({"query":"absent","mode":"literal","scope":"references"}),
					)]);
					complete(&b.f, reader.id).await;

					// Assert
					let reader = b.f.store.run(&TEST_FIXTURE, reader.id).await.unwrap();
					assert_eq!(reader.phase(), RunPhase::Completed, "{:?}", reader.causes);
					let requests = b.requests.lock().unwrap()[seen..].to_vec();
					assert!(!requests.is_empty());
					for request in &requests {
						let request = request.to_string();
						assert!(!request.contains(gone), "the gone fact leaves the context");
						for fact in retained {
							assert!(
								request.contains(fact),
								"a retained fact must reach the model"
							);
						}
					}
					b.close().await;
				});
		})
		.unwrap()
		.join()
		.unwrap();
}

/// Run-start recall ranks the Agent's accessible facts across Threads.
/// Legacy Units follow the pre-migration Tenant setting.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tenant_agent_scope_recalls_the_same_agents_facts_from_another_thread(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(4)
				.thread_stack_size(16 * 1024 * 1024)
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
					// Arrange: the research Agent learns a fact in its first Thread.
					let b = Batching::new(runtime, scripted_model, 1).await;
					let pool = b.f.store.pool.fixture_driver().clone();
					let fact = "The staging deploy key rotates every quarter.";
					let weaker = "Deploy jobs use rolling restarts.";
					let unrelated = "Mercury orbits Sol.";
					let printer = format!(
						"The printer uses the toner in the cabinet under the desk by the window. The manual is in the drawer. {}",
						"Toner inventory updated. ".repeat(28)
					);
					let source = learn_under_root(&b, b.task).await;
					let units = learn(
						&b,
						&source,
						&[weaker, fact, unrelated, &printer],
						"staging deploy key",
					)
					.await;
					let title = "Rotate the staging deploy key";
					let description = "Check who can handle this before Friday.";

					// Retain the pre-migration local scope while seeding a weak local match.
					sqlx::query(
						"INSERT INTO memory_tenant_scope (tenant,scope,revision,updated_at) VALUES ('acme','workspace',1,now())",
					)
					.execute(&pool)
					.await
					.unwrap();
					// Seed a weak local match and confirm it fits by itself.
					let local = learn_under_root(&b, task_in_new_thread(&b, title, description).await).await;
					let local_units = learn(&b, &local, &[&printer], "staging deploy key").await;
					let local_only = b
						.delegate(task_in_thread(&b, local.thread_id, title, description).await)
						.await;
					complete(&b.f, local_only.id).await;
					let local_only = b.f.store.run(&TEST_FIXTURE, local_only.id).await.unwrap();
					assert_eq!(start_recall_units(&local_only), local_units);

					sqlx::query("DELETE FROM memory_tenant_scope WHERE tenant='acme'")
						.execute(&pool)
						.await
						.unwrap();
					let seen = b.requests.lock().unwrap().len();
					let widened = b
						.delegate(task_in_thread(&b, local.thread_id, title, description).await)
						.await;
					complete(&b.f, widened.id).await;

					// Assert
					let local = b.f.store.run(&TEST_FIXTURE, local.id).await.unwrap();
					assert!(
						start_recall_units(&local).is_empty(),
						"the explicit Thread scope stays within one Thread"
					);
					let widened = b.f.store.run(&TEST_FIXTURE, widened.id).await.unwrap();
					assert_eq!(widened.phase(), RunPhase::Completed, "{:?}", widened.causes);
					assert_eq!(
						start_recall_units(&widened),
						vec![units[1], units[0]],
						"distinct matches outrank repeated boilerplate in both banks"
					);
					let requests = b.requests.lock().unwrap()[seen..].to_vec();
					assert!(
						requests
							.iter()
							.any(|request| request.to_string().contains(fact)),
						"the recalled fact must reach the model"
					);
					// A row written before the migration has the column default. Keep
					// its local audience and an existing explicit opt-in to Agent sharing.
					upgrade_existing_facts(&b).await;
					let hidden = recall_task(
						&b,
						task_in_thread(&b, local.thread_id, title, description).await,
					)
					.await;
					assert_eq!(hidden, local_units);
					let visible_here = recall_task(
						&b,
						task_in_thread(&b, source.thread_id, title, description).await,
					)
					.await;
					assert!(visible_here.contains(&units[1]));
					sqlx::query(
						"INSERT INTO memory_tenant_scope (tenant,scope,revision,updated_at) VALUES ('acme','tenant_agent',1,now())",
					)
					.execute(&pool)
					.await
					.unwrap();
					let visible_again = recall_task(
						&b,
						task_in_thread(&b, local.thread_id, title, description).await,
					)
					.await;
					assert_eq!(visible_again, vec![units[1], units[0]]);
					b.close().await;
				});
		})
		.unwrap()
		.join()
		.unwrap();
}

/// Replay the actual migration over populated banks in the disposable database.
async fn upgrade_existing_facts(b: &Batching) {
	use reinhardt::db::{
		backends::DatabaseConnection,
		migrations::{DatabaseMigrationExecutor, FilesystemSource, MigrationSource},
	};
	let connection =
		DatabaseConnection::connect_postgres_with_pool_size(b._runtime.owner_url(), Some(2))
			.await
			.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(connection);
	let source =
		FilesystemSource::new(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let migration = source
		.get_migration("knowledge", "0069_memory_request_scope")
		.await
		.unwrap();
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	executor.apply_migrations(&[migration]).await.unwrap();
}

async fn recall_task(b: &Batching, task: Uuid) -> Vec<Uuid> {
	let reader = b.delegate(task).await;
	complete(&b.f, reader.id).await;
	start_recall_units(&b.f.store.run(&TEST_FIXTURE, reader.id).await.unwrap())
}

/// Run the `memory_recall` tool once and return the recalled text it handed
/// back to the model.
async fn tool_recall(b: &Batching, task: Uuid, text: &str) -> String {
	let run = b.delegate(task).await;
	b.script(&[(
		"probe",
		"memory_recall",
		json!({"text":text,"time":null,"kinds":[],"max_tokens":8192}),
	)]);
	let worker = Harness {
		federation: b.f.clone(),
	};
	while b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap().phase() != RunPhase::ToolCall {
		assert!(worker.worker_once().await.unwrap());
	}
	assert!(worker.worker_once().await.unwrap());
	let run = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	let recalled = run
		.context
		.history
		.iter()
		.filter_map(|entry| match &entry.event {
			ContextEvent::Tool { call, result, .. } if call.name == "memory_recall" => {
				Some(result.to_string())
			}
			_ => None,
		})
		.collect::<Vec<_>>()
		.join("\n");
	complete(&b.f, run.id).await;
	recalled
}

/// Create a Task in `thread` and place it under `owner`'s Duty.
async fn duty_task_in(
	b: &Batching,
	pool: &sqlx::PgPool,
	thread: Uuid,
	owner: Option<Uuid>,
	title: &str,
	description: &str,
) -> Uuid {
	// The Thread is made straight in the store, with no request and no Root
	// Task; each case runs its own top-level Task there, which the API would
	// refuse (a top-level Thread starts from a request).
	let input: aidash_domain::NewTask =
		serde_json::from_value(json!({"title":title,"description":description,"parent_id":null}))
			.unwrap();
	let task =
		b.f.store
			.create_task(&TEST_FIXTURE, thread, &input, "alice", None)
			.await
			.unwrap()
			.id;
	let mut set_duty = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *set_duty,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(task)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("duty_id"), owner)
				.and_where(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
						.eq(reinhardt::query::Expr::value(task)),
				);
		},
	)
	.await
	.unwrap();
	set_duty.commit().await.unwrap();
	let _ = pool;
	task
}

/// The execution identity stays the same throughout. Only the requester,
/// source visibility and Duty of the requesting Task change.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tenant_agent_scope_checks_requester_deletion_and_duty(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(4)
				.thread_stack_size(16 * 1024 * 1024)
				.enable_all()
				.build()
				.unwrap()
				.block_on(requester_and_duty(runtime, scripted_model));
		})
		.unwrap()
		.join()
		.unwrap();
}
async fn requester_and_duty(runtime: RuntimeFixture, scripted_model: ScriptedModel) {
	let b = Batching::new(runtime, scripted_model, 1).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	let thread =
		b.f.store
			.task(&TEST_FIXTURE, b.task)
			.await
			.unwrap()
			.thread_id;
	let register = |title: &'static str| {
		let b = &b;
		async move {
			let (status, duty) = common::post(
				&b.app,
				&b.token,
				&format!("/api/threads/{thread}/duties"),
				json!({
					"title": title,
					"mission": "Check the staging deploy key",
					"agent": {"id": "research", "version": AGENT_VERSION},
				}),
			)
			.await;
			assert_eq!(status, 200, "{duty}");
			serde_json::from_value::<Uuid>(duty["id"].clone()).unwrap()
		}
	};
	let duty = register("Key rotation").await;
	let other = register("Release checks").await;
	// Place the source Task under the Duty so its facts belong to the Duty.
	let mut set_duty = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *set_duty,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(b.task)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("duty_id"), duty)
				.and_where(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
						.eq(reinhardt::query::Expr::value(b.task)),
				);
		},
	)
	.await
	.unwrap();
	set_duty.commit().await.unwrap();
	let source = b.delegate(b.task).await;
	let title = "Rotate the staging deploy key";
	let description = "Find the staging deploy key schedule";
	let fact_text = "The staging deploy key rotates every quarter.";
	let fact = learn(&b, &source, &[fact_text], "staging deploy key").await[0];
	let mut policy: Value =
		sqlx::query_scalar("SELECT document FROM authorization_bundles WHERE tenant='acme'")
			.fetch_one(&pool)
			.await
			.unwrap();
	policy["subjects"]["bob"] = json!({"kind": "user"});
	common::replace_policy(&b.f.store, "acme", policy.clone()).await;
	let bob =
		b.f.store
			.create_thread(
				&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
				"bob",
				"Duty follow-up",
			)
			.await
			.unwrap()
			.id;
	let duty_task_id = |owner: Option<Uuid>| {
		let b = &b;
		let pool = &pool;
		async move { duty_task_in(b, pool, bob, owner, title, description).await }
	};
	let duty_task = |owner: Option<Uuid>| {
		let b = &b;
		let pool = &pool;
		async move {
			let task = duty_task_in(b, pool, bob, owner, title, description).await;
			recall_task(b, task).await
		}
	};
	assert!(duty_task(Some(duty)).await.contains(&fact));
	assert!(!duty_task(None).await.contains(&fact));
	assert!(!duty_task(Some(other)).await.contains(&fact));
	let mut denied = policy.clone();
	denied["policies"].as_array_mut().unwrap().push(json!({
		"id": "hide-source",
		"effect": "deny",
		"subjects": {"ids": ["bob"]},
		"actions": ["thread.read"],
		"resources": {"kinds": ["thread"], "ids": [source.thread_id]},
	}));
	common::replace_policy(&b.f.store, "acme", denied).await;
	assert!(!duty_task(Some(duty)).await.contains(&fact));
	common::replace_policy(&b.f.store, "acme", policy).await;
	assert!(duty_task(Some(duty)).await.contains(&fact));
	// Decision 37: a Duty's facts cross its Threads even under an explicit
	// per-Thread Tenant scope. A non-Duty requester still does not see them.
	sqlx::query(
		"INSERT INTO memory_tenant_scope (tenant,scope,revision,updated_at) VALUES ('acme','workspace',1,now())",
	)
	.execute(&pool)
	.await
	.unwrap();
	assert!(duty_task(Some(duty)).await.contains(&fact));
	assert!(!duty_task(None).await.contains(&fact));
	assert!(!duty_task(Some(other)).await.contains(&fact));
	assert!(
		tool_recall(&b, duty_task_id(Some(duty)).await, "staging deploy key")
			.await
			.contains(fact_text)
	);
	assert!(
		!tool_recall(&b, duty_task_id(None).await, "staging deploy key")
			.await
			.contains(fact_text)
	);
	let mut delete_thread = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *delete_thread,
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			source.thread_id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("deleted_at"),
					reinhardt::query::Expr::cust("now()"),
				)
				.and_where(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
						.eq(reinhardt::query::Expr::value(source.thread_id)),
				);
		},
	)
	.await
	.unwrap();
	delete_thread.commit().await.unwrap();
	assert!(!duty_task(Some(duty)).await.contains(&fact));
	b.close().await;
}

/// #852 decision 8 keeps lost authority as the one memory failure. A Run that
/// recalled another Thread's fact under the Tenant's `tenant_agent` scope
/// must stop when the Tenant narrows the scope again, even though that fact
/// also left the bank (a change that alone would not stop it).
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn narrowing_the_scope_stops_a_run_that_recalled_a_changed_foreign_fact(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(4)
				.thread_stack_size(16 * 1024 * 1024)
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
					// Arrange: a fact from another Thread, recalled at start.
					let b = Batching::new(runtime, scripted_model, 1).await;
					let pool = b.f.store.pool.fixture_driver().clone();
					let source = b.delegate(b.task).await;
					let unit = learn(
						&b,
						&source,
						&["The staging deploy key rotates every quarter."],
						"staging deploy key",
					)
					.await[0];
					sqlx::query(
						"INSERT INTO memory_tenant_scope (tenant, scope, revision, updated_at) \
						 VALUES ('acme', 'tenant_agent', 1, now())",
					)
					.execute(&pool)
					.await
					.unwrap();
					let reader = b
						.delegate(
							task_in_new_thread(
								&b,
								"Prepare the staging rollout",
								"Find out who owns the deploy key for this change.",
							)
							.await,
						)
						.await;
					b.script(&[(
						"before",
						"file_search",
						json!({"query":"absent","mode":"literal","scope":"references"}),
					)]);
					let worker = Harness {
						federation: b.f.clone(),
					};
					while b
						.f
						.store
						.run(&TEST_FIXTURE, reader.id)
						.await
						.unwrap()
						.phase() != RunPhase::ToolCall
					{
						assert!(worker.worker_once().await.unwrap());
					}
					assert!(worker.worker_once().await.unwrap());
					assert!(
						start_recall_units(&b.f.store.run(&TEST_FIXTURE, reader.id).await.unwrap())
							.contains(&unit)
					);

					// Act: the fact leaves its bank and the Tenant narrows the scope.
					let mut drop_fact = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
					aidash_server::database::lock_order::execute_update_for_mode(
						&mut *drop_fact,
						aidash_server::database::lock_order::LockResource::MemoryUnits,
						vec![aidash_server::database::lock_order::LockKey::Uuid(unit)],
						aidash_server::database::lock_order::LockMode::NoKeyUpdate,
						true,
						|update| {
							update
								.value(reinhardt::query::Alias::new("deleted"), true)
								.and_where(
									reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
										.eq(reinhardt::query::Expr::value(unit)),
								);
						},
					)
					.await
					.unwrap();
					drop_fact.commit().await.unwrap();
					sqlx::query(
						"UPDATE memory_tenant_scope SET scope = 'workspace', revision = 2 \
						 WHERE tenant = 'acme'",
					)
					.execute(&pool)
					.await
					.unwrap();
					b.script(&[(
						"after",
						"file_search",
						json!({"query":"absent","mode":"literal","scope":"references"}),
					)]);
					for _ in 0..16 {
						let phase =
							b.f.store
								.run(&TEST_FIXTURE, reader.id)
								.await
								.unwrap()
								.phase();
						if phase == RunPhase::Completed || !worker.worker_once().await.unwrap() {
							break;
						}
					}

					// Assert
					let reader = b.f.store.run(&TEST_FIXTURE, reader.id).await.unwrap();
					assert_ne!(
						reader.phase(),
						RunPhase::Completed,
						"lost authority must stop the Run: {:?}",
						reader.state
					);
					b.close().await;
				});
		})
		.unwrap()
		.join()
		.unwrap();
}

/// Exercise the person-facing deletion, the Run's read journal and the next
/// provider request together. The learned facts cite the reader's Journal.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn person_deletion_marks_transitive_facts_and_notifies_the_active_reader(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(4)
				.thread_stack_size(16 * 1024 * 1024)
				.enable_all()
				.build()
				.unwrap()
				.block_on(async move {
					let b = Batching::new(runtime, scripted_model, 1).await;
					// Learn under a child: finishing the Root Task would close the
					// Thread to the children added below.
					let thread =
						b.f.store
							.task(&TEST_FIXTURE, b.task)
							.await
							.unwrap()
							.thread_id;
					let source = b
						.delegate(
							task_in_thread(&b, thread, "Staging deploy key", "Note the rotation.")
								.await,
						)
						.await;
					let deleted = "The staging deploy key rotates every quarter.";
					let first = learn(&b, &source, &[deleted], "staging deploy key").await[0];
					let reader = b
						.delegate(
							task_in_thread(
								&b,
								thread,
								"Staging deploy key",
								"Check this before Friday.",
							)
							.await,
						)
						.await;
					let quote = "The warehouse dispatch schedule allows same-day orders.";
					let unrelated = "Invoices are settled by bank transfer.";
					let learned =
						learn(&b, &reader, &[quote, unrelated], "staging deploy key").await;
					let reader = b.f.store.run(&TEST_FIXTURE, reader.id).await.unwrap();
					assert!(start_recall_units(&reader).contains(&first));

					let downstream = b
						.delegate(
							task_in_thread(
								&b,
								thread,
								"Warehouse dispatch schedule",
								"Check this before Friday.",
							)
							.await,
						)
						.await;
					let invoice = "Warehouse dispatch logs use consecutive numbers.";
					let downstream_id =
						learn(&b, &downstream, &[invoice], "warehouse dispatch schedule").await[0];
					let downstream = b.f.store.run(&TEST_FIXTURE, downstream.id).await.unwrap();
					assert!(start_recall_units(&downstream).contains(&learned[0]));
					assert!(!start_recall_units(&downstream).contains(&first));

					let active = b
						.delegate(
							task_in_thread(
								&b,
								thread,
								"Warehouse dispatch schedule",
								"Check this before Friday.",
							)
							.await,
						)
						.await;
					let worker = Harness {
						federation: b.f.clone(),
					};
					assert!(worker.worker_once().await.unwrap());
					let active = b.f.store.run(&TEST_FIXTURE, active.id).await.unwrap();
					assert_eq!(active.phase(), RunPhase::Thinking);
					assert!(start_recall_units(&active).contains(&learned[0]));

					let bank = reader
						.context
						.history
						.iter()
						.find_map(|entry| {
							let ContextEvent::MemoryRecall { sources, .. } = &entry.event else {
								return None;
							};
							sources.iter().find_map(|source| match source {
								aidash_domain::memory::Evidence::Unit { id, bank, .. }
									if *id == first =>
								{
									Some(bank)
								}
								_ => None,
							})
						})
						.unwrap();
					let provider = json!({"id":"aidash.memory","version":"1.0.0"});
					let (status, preview) = common::post(
						&b.app,
						&b.token,
						&format!("/api/threads/{thread}/memory/units/impact"),
						json!({"bank":bank,"provider":provider,"units":[first]}),
					)
					.await;
					assert_eq!(status, 200, "{preview}");
					assert_eq!(
						preview["units"][0]["person_deletion"],
						json!({"facts_to_mark":3,"runs_to_notify":1})
					);
					assert!(!preview.to_string().contains(deleted));

					let (status, outcome) = common::post(
						&b.app,
						&b.token,
						&format!("/api/threads/{thread}/memory/units/mutate"),
						json!({"operation_id":Uuid::now_v7(),"bank":bank,"provider":provider,"changes":[
							{"operation":"delete","id":first,"expected_revision":1}
						]}),
					)
					.await;
					assert_eq!(status, 200, "{outcome}");

					let request_start = b.requests.lock().unwrap().len();
					complete(&b.f, active.id).await;
					let active = b.f.store.run(&TEST_FIXTURE, active.id).await.unwrap();
					assert_eq!(active.phase(), RunPhase::Completed, "{:?}", active.causes);
					let notices: Vec<_> = active
						.context
						.events()
						.map(|event| serde_json::to_value(event).unwrap())
						.filter(|event| event["kind"] == "memory_deletion_notice")
						.collect();
					assert_eq!(notices.len(), 1);
					assert_eq!(notices[0]["notice"]["deleted_text"], deleted);
					assert_eq!(notices[0]["notice"]["read_deleted_unit"], false);
					let (status, details) =
						common::get(&b.app, &b.token, &format!("/api/executions/{}", active.id))
							.await;
					assert_eq!(status, 200, "{details}");
					assert_eq!(details["memory_notice_received"], true);
					assert!(
						notices[0]["notice"]["marked_facts"]
							.as_array()
							.unwrap()
							.contains(&json!({"id":learned[0],"text":quote}))
					);
					assert!(
						b.requests.lock().unwrap()[request_start]
							.to_string()
							.contains(deleted)
					);

					let (status, listed) = common::post(
						&b.app,
						&b.token,
						&format!("/api/threads/{thread}/memory/units/query"),
						json!({"bank":bank,"provider":provider}),
					)
					.await;
					assert_eq!(status, 200, "{listed}");
					for id in [learned[0], learned[1], downstream_id] {
						let fact = listed["units"]
							.as_array()
							.unwrap()
							.iter()
							.find(|fact| fact["id"] == id.to_string())
							.unwrap();
						assert_eq!(fact["revision"], 1);
						assert_eq!(fact["stale"], false);
						assert_eq!(fact["deletion_marks"][0]["deleted_text"], deleted);
					}

					// Purging the deleted Unit drops its quote everywhere it was
					// copied, but keeps each mark and queued notice.
					use reinhardt::query::{
						Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query,
						QueryStatementBuilder as _,
					};
					let pool = b.f.store.pool.fixture_driver().clone();
					sqlx::query(
						&Query::update()
							.table(Alias::new("memory_purge_jobs"))
							.value(
								Alias::new("purge_after"),
								chrono::Utc::now() - chrono::Duration::seconds(1),
							)
							.and_where(Expr::col("unit_id").eq(Expr::value(first)))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&pool)
					.await
					.unwrap();
					aidash_server::semantic::worker::sweep(&b.f.store)
						.await
						.unwrap();
					let state: String = sqlx::query_scalar(
						&Query::select()
							.column(Alias::new("state"))
							.from(Alias::new("memory_purge_jobs"))
							.and_where(Expr::col("unit_id").eq(Expr::value(first)))
							.to_string(PostgresQueryBuilder),
					)
					.fetch_one(&pool)
					.await
					.unwrap();
					assert_eq!(state, "purged");
					let quote: Option<String> = sqlx::query_scalar(
						&Query::select()
							.column(Alias::new("deleted_quote"))
							.from(Alias::new("memory_units"))
							.and_where(Expr::col("id").eq(Expr::value(first)))
							.to_string(PostgresQueryBuilder),
					)
					.fetch_one(&pool)
					.await
					.unwrap();
					assert_eq!(
						quote.as_deref(),
						Some(aidash_domain::memory::DeletionMark::PURGED_TEXT)
					);
					for (table, column) in [
						("memory_units", "deletion_marks"),
						("memory_run_read_gates", "deletion_notices"),
						("memory_remote_read_gates", "deletion_notices"),
					] {
						let copies: Vec<Option<Value>> = sqlx::query_scalar(
							&Query::select()
								.column(Alias::new(column))
								.from(Alias::new(table))
								.to_string(PostgresQueryBuilder),
						)
						.fetch_all(&pool)
						.await
						.unwrap();
						let copies = serde_json::to_string(&copies).unwrap();
						assert!(!copies.contains(deleted), "{table} kept the quote");
						if table != "memory_remote_read_gates" {
							assert!(
								copies.contains(&json!(first).to_string()),
								"{table} must keep the mark or notice"
							);
						}
					}
					b.close().await;
				});
		})
		.unwrap()
		.join()
		.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn memory_lookup_loads_and_adopts_three_reads_in_one_batch(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	let b = Batching::configured(runtime, scripted_model, 3, &[], false, true).await;
	let id = Uuid::new_v4();
	sqlx::query("INSERT INTO memory_documents(id,tenant,scope_kind,virtual_path,doc_kind,title,body,maturity,verification,revision,revoked,metadata,created_at,updated_at) VALUES ($1,'acme','tenant','guide.md','topic','Guide',$2,'pattern','unverified',1,false,'{}',now(),now())")
 .bind(id).bind("Title\n東京の手順").execute(b.f.store.pool.fixture_driver()).await.unwrap();
	let run = b.delegate(b.task).await;
	let snapshot = run.context.binding_snapshot.as_ref().unwrap();
	for name in ["memory_list", "memory_grep", "memory_read"] {
		let binding = snapshot.operation(name).unwrap();
		b.script(&[(
			&format!("load-{name}"),
			"capability_load",
			json!({"alias":name,"digest":binding.digest}),
		)]);
	}
	b.script(&[
		("list", "memory_list", json!({"scope":"tenant"})),
		(
			"grep",
			"memory_grep",
			json!({"scope":"tenant","query":"東京"}),
		),
		(
			"read",
			"memory_read",
			json!({"scope":"tenant","path":"guide.md","from_line":2}),
		),
	]);
	let steps = complete(&b.f, run.id).await;
	let batch = steps
		.iter()
		.find(|step| {
			step.before
				.state
				.tool()
				.is_ok_and(|t| t.response.tool_calls.len() == 3 && t.cursor == 0)
		})
		.expect("three lookups");
	assert_eq!(batch.after.state.tool().unwrap().cursor, 3);
	let finished = b.f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	let events = tool_events(&finished);
	let data = |name: &str| events.iter().find(|(_, op, _)| op == name).unwrap().2["data"].clone();
	assert_eq!(data("memory_list")["entries"][0]["title"], "Guide");
	assert_eq!(data("memory_grep")["entries"][0]["from_line"], 2);
	assert_eq!(data("memory_read")["text"], "東京の手順");
	let count: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM memory_document_reads WHERE run_id=$1 AND document_id=$2 AND revision=1",
	)
	.bind(run.id)
	.bind(id)
	.fetch_one(b.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(count, 1);
	b.close().await;
}
