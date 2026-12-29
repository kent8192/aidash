//! Tool Batches: atomic batch admission in the invocation journal, the
//! registry contract for batching settings, and model-driven batches of real
//! core file reads.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::ports::execution::ToolSlots;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	Error,
	capabilities::{Profile, Runtime},
	context::ContextEvent,
	domain::{Run, RunPhase, RunState},
	federation::Federation,
	harness::Harness,
	store::{Invocation, Store},
};
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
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
		let mut config = json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Test","exposure":{"version":"deferred@1"},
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
		f.store = aidash_server::semantic::services::memory_recovery::initialize(
			&f.store,
			root.path().join("recovery"),
		)
		.await
		.unwrap();
		let app = common::application(f.clone()).await;
		let (mut policy, token, task) =
			common::bootstrap_unassigned(&f, &app, &endpoint, false, true).await;
		let mut agent = crate::common::registry_entry(
			&f.registry,
			&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
			"research",
			"1.0.0",
		)
		.await;
		agent.version = AGENT_VERSION.into();
		agent.binding_normalization = None;
		if deferred {
			agent.config = json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Look up documents","exposure":{"version":"deferred@1"},"bindings":[]});
		}
		if images {
			let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
			let mut model =
				crate::common::registry_entry(&f.registry, &tenant, "model", "1.0.0").await;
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
		aidash_server::database::test_root(async |outside| {
			self.f.store.runs(outside, &TEST_FIXTURE).await
		})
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
		let before = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run).await
		})
		.await
		.unwrap();
		if before.phase() == RunPhase::Completed {
			return steps;
		}
		let started = Instant::now();
		assert!(worker.worker_once().await.unwrap(), "{:?}", before.state);
		let elapsed = started.elapsed();
		let after = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run).await
		})
		.await
		.unwrap();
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
	test_root(async |outside| {
		f.store
			.events(outside, &TEST_FIXTURE, 0, None, 10_000)
			.await
	})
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
	let finished = aidash_server::database::test_root(async |outside| {
		b.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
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
	use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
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
	while aidash_server::database::test_root(async |outside| {
		b.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap()
	.phase()
		!= RunPhase::ToolCall
	{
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
	// It runs on a task of its own: this one holds the lock (ADR 0224).
	let step = tokio::time::timeout(
		Duration::from_secs(20),
		tokio::spawn(async move { worker.worker_once().await }),
	)
	.await;
	reader.rollback().await.unwrap();
	// Assert: batched reads never wait for an exclusive Working Area lock.
	assert!(
		step.expect("batched reads must not take an exclusive area lock")
			.unwrap()
			.unwrap()
	);
	let after = aidash_server::database::test_root(async |outside| {
		b.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(after.state.tool().unwrap().cursor, 2);
	b.close().await;
}

/// A row lock held by a task of its own: the test's task starts roots while the
/// lock is held (ADR 0224).
struct BatchRowHold {
	release: tokio::sync::oneshot::Sender<()>,
	holder: tokio::task::JoinHandle<()>,
}

impl BatchRowHold {
	async fn release(self) {
		self.release.send(()).unwrap();
		self.holder.await.unwrap();
	}
}

/// Block a dispatch or its result write. Neither fixture lock touches the
/// policy row, so only the worker can keep the Authority Change waiting.
async fn hold_batch_row(
	store: &Store,
	table: &'static str,
	row: reinhardt::query::SimpleExpr,
) -> (BatchRowHold, i32) {
	let store = store.clone();
	let (held_tx, held_rx) = tokio::sync::oneshot::channel();
	let (release, released) = tokio::sync::oneshot::channel();
	let holder = tokio::spawn(async move {
		let (transaction, pid) = lock_batch_row(&store, table, row).await;
		held_tx.send(pid).unwrap();
		let _ = released.await;
		transaction.rollback().await.unwrap();
	});
	let pid = held_rx.await.expect("the row must be locked");
	(BatchRowHold { release, holder }, pid)
}

async fn lock_batch_row(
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
		"invocations" => aidash_server::database::lock_order::LockResource::Invocations,
		"tasks" => aidash_server::database::lock_order::LockResource::Tasks,
		"task_executions" => aidash_server::database::lock_order::LockResource::TaskExecutions,
		"threads" => aidash_server::database::lock_order::LockResource::Threads,
		other => panic!("unexpected table in lock_batch_row: {other}"),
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

/// The policy revision, read on a task of its own: the worker's root is live on
/// the test's.
async fn current_revision(store: &aidash_server::store::Store) -> i64 {
	let policy = aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	};
	tokio::spawn(async move {
		aidash_server::database::test_root(async |outside| policy.snapshot(outside, "acme").await)
			.await
	})
	.await
	.unwrap()
	.unwrap()
	.revision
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
		let current = aidash_server::database::test_root(async |outside| {
			store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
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
	let before =
		aidash_server::database::test_root(async |outside| policy.snapshot(outside, "acme").await)
			.await
			.unwrap();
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
			holder.release().await;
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
			assert_eq!(current_revision(store).await, before.revision);
			holder.release().await;
		} else {
			holder.release().await;
			let (status, body) = request.await;
			assert_eq!(status, 200, "{body}");
			// Read independently as soon as the change returns, before
			// joining the worker. Both results must already be adopted.
			let (reader, id) = (store.clone(), run.id);
			let saved = tokio::spawn(async move {
				aidash_server::database::test_root(async |outside| {
					reader.run(outside, &TEST_FIXTURE, id).await
				})
				.await
			})
			.await
			.unwrap()
			.unwrap();
			assert_eq!(saved.state.tool().unwrap().cursor, 2);
			assert_eq!(tool_events(&saved).len(), 2);
			assert_eq!(current_revision(store).await, before.revision + 1);
		}
	};
	let (step, ()) = tokio::time::timeout(Duration::from_secs(60), async {
		// The worker is another process: a transaction of the request must not
		// count as one that its task holds.
		let stepping = Harness {
			federation: b.f.clone(),
		};
		tokio::join!(
			tokio::spawn(async move { stepping.worker_once().await }),
			change
		)
	})
	.await
	.expect("the authority wait and both reads must finish");
	assert!(step.unwrap().unwrap());
	let first = aidash_server::database::test_root(async |outside| {
		store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(first.state.tool().unwrap().cursor, 2);
	assert_eq!(first.state.tool().unwrap().batch_end, None);

	assert!(worker.worker_once().await.unwrap());
	let after = aidash_server::database::test_root(async |outside| {
		store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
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
	let stored = aidash_server::database::test_root(async |outside| {
		b.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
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
	let stored = aidash_server::database::test_root(async |outside| {
		b.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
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
	let unchanged = aidash_server::database::test_root(async |outside| {
		b.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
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
				let observed = tool_events(
					&aidash_server::database::test_root(async |outside| {
						b.f.store.run(outside, &TEST_FIXTURE, run.id).await
					})
					.await
					.unwrap(),
				);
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
					while aidash_server::database::test_root(async |outside| {
						b.f.store.run(outside, &TEST_FIXTURE, run.id).await
					})
					.await
					.unwrap()
					.phase() != RunPhase::ToolCall
					{
						assert!(worker.worker_once().await.unwrap());
					}
					tokio::time::timeout(Duration::from_secs(30), worker.worker_once())
						.await
						.expect("offloading step must finish")
						.unwrap();
					let after = aidash_server::database::test_root(async |outside| {
						b.f.store.run(outside, &TEST_FIXTURE, run.id).await
					})
					.await
					.unwrap();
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
					let after = aidash_server::database::test_root(async |outside| {
						b.f.store.run(outside, &TEST_FIXTURE, run.id).await
					})
					.await
					.unwrap();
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
	let thread = aidash_server::database::test_root(async |outside| {
		b.f.store.task(outside, &TEST_FIXTURE, b.task).await
	})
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
	run: Run,
	read_seq: i64,
	message: Uuid,
}

const RUN_FACT: &str = "The calibration threshold for Kestrel is 37 millivolts.";
const MESSAGE_FACT: &str = "The inspection interval for Kestrel is eleven months.";

impl Unlearned {
	async fn new(b: &Batching) -> Self {
		let task = aidash_server::database::test_root(async |outside| {
			b.f.store.task(outside, &TEST_FIXTURE, b.task).await
		})
		.await
		.unwrap();
		b.enable_hosted_memory(task.thread_id).await;
		let run = b.delegate(b.task).await;
		let (read_seq, _) = read_and_close(b, run.id).await;
		let run = aidash_server::database::test_root(async |outside| {
			b.f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
		let message = post_memory_source(b, &b.token, task.thread_id, MESSAGE_FACT).await;
		Self {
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
/// fact it cannot repair is dropped alone and logged with its reason. The source
/// stays `partial`, and its Episode keeps the other facts.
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
	assert_eq!(episode_facts(&pool).await, [RUN_FACT, MESSAGE_FACT]);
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
		assert_eq!(
			status,
			if inverted { "partial" } else { "complete" },
			"{extraction:?}"
		);
		let episode = episode.expect("a source with an admitted fact publishes its Episode");
		assert_eq!(episode["aliases"], json!(["Common Kestrel", "Kestrel"]));
		assert_eq!(episode["domain"], json!(["device"]));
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

/// The sorted texts of the facts in every readable Episode about Kestrel.
async fn episode_facts(pool: &sqlx::PgPool) -> Vec<String> {
	let bodies: Vec<String> = sqlx::query_scalar(
		"SELECT body FROM memory_documents WHERE doc_kind = 'episode' AND NOT revoked",
	)
	.fetch_all(pool)
	.await
	.unwrap();
	let mut facts: Vec<String> = bodies
		.iter()
		.flat_map(|body| body.lines())
		.filter_map(|line| line.strip_prefix("- ")?.split_once(" — "))
		.map(|(_, text)| text.to_owned())
		.filter(|text| text.contains("Kestrel"))
		.collect();
	facts.sort();
	facts
}

/// A memory engine job's state and the claim that holds it.
async fn job_claim(pool: &sqlx::PgPool, job: Uuid) -> (String, Option<Uuid>) {
	sqlx::query_as("SELECT state, claim FROM memory_engine_jobs WHERE id = $1")
		.bind(job)
		.fetch_one(pool)
		.await
		.unwrap()
}

/// #2079. A job that cannot read its source Thread holds up neither the provider
/// dispatch nor the settlement of its sibling, and runs once the Thread is free.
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
	let b = Batching::new(runtime, scripted_model, 1).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	let thread = async |id| {
		aidash_server::database::test_root(async |outside| {
			b.f.store.task(outside, &TEST_FIXTURE, id).await
		})
		.await
		.unwrap()
		.thread_id
	};
	let a = thread(b.task).await;
	let second = thread(b.new_task().await).await;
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

	let sweep = || {
		let store = b.f.store.clone();
		async move { aidash_server::semantic::worker::sweep(&store).await }
	};
	tokio::time::timeout(Duration::from_secs(60), async {
		// Interrupt the sweep between its discovery and its dispatch, where it
		// prunes the closing prefixes. The next sweep recovers the persisted jobs.
		let mut gate = pool.begin().await.unwrap();
		// LOCK TABLE is a fixture synchronization command without a Query builder.
		sqlx::query("LOCK TABLE memory_closing_prefixes IN SHARE MODE")
			.execute(&mut *gate)
			.await
			.unwrap();
		let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
			.fetch_one(&mut *gate)
			.await
			.unwrap();
		let mut sweeps = tokio::task::JoinSet::new();
		sweeps.spawn(sweep());
		let blocked = Query::select()
			.expr(Expr::value(1))
			.from("pg_stat_activity")
			.and_where(SimpleExpr::CustomWithExpr(
				"? = ANY(pg_blocking_pids(pid))".into(),
				vec![Expr::value(pid).into()],
			))
			.to_string(PostgresQueryBuilder);
		while sqlx::query(&blocked)
			.fetch_optional(&pool)
			.await
			.unwrap()
			.is_none()
		{
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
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
		let mut held = b.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::scalar_one::<i32>(
			&mut *held,
			aidash_server::database::lock_order::LockResource::Threads,
			vec![aidash_server::database::lock_order::LockKey::Uuid(a)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			None,
			Query::select()
				.expr(Expr::cust("1"))
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(a)))
				.to_owned(),
		)
		.await
		.unwrap();
		sweeps.spawn(sweep());
		while job_claim(&pool, b_job).await.0 != "complete" {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		assert_eq!((calls(first_text), calls(second_text)), (0, 1));
		let waiting = job_claim(&pool, a_job).await.0;
		assert!(
			matches!(waiting.as_str(), "pending" | "running"),
			"{waiting}"
		);
		held.rollback().await.unwrap();
		sweeps.join_next().await.unwrap().unwrap().unwrap();
		// The sweep may have put the job off before the Thread was free.
		while job_claim(&pool, a_job).await.0 != "complete" {
			let due = Query::update()
				.table("memory_engine_jobs")
				.value("next_attempt", chrono::Utc::now())
				.and_where(Expr::col("id").eq(Expr::value(a_job)))
				.and_where(Expr::col("state").eq("pending"))
				.to_string(PostgresQueryBuilder);
			sqlx::query(&due).execute(&pool).await.unwrap();
			sweep().await.unwrap();
		}
		assert_eq!((calls(first_text), calls(second_text)), (1, 1));
	})
	.await
	.expect("the independent dispatch and both settlements must finish");
	b.close().await;
}

/// Put a Budget of the Tenant at its Hard Limit.
async fn exhaust_tenant_budget(pool: &sqlx::PgPool) {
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
	sqlx::query(&budget).execute(pool).await.unwrap();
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
	sqlx::query(&spend).execute(pool).await.unwrap();
}

/// #2747: a learning job that nobody pays for is not tried over and over. The daily
/// allowance lets it go on once it renews or a person raises it, and a Budget is
/// asked again every hour.
#[rstest::rstest]
#[case::allowance(true)]
#[case::budget(false)]
#[tokio::test]
async fn a_refused_learning_job_waits_for_its_allowance_or_budget(
	#[case] allowance: bool,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	type Time = chrono::DateTime<chrono::Utc>;
	// Arrange
	let b = Batching::with_files(runtime, scripted_model, 1, &[RUN_FACT.to_owned()]).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	let unlearned = Unlearned::new(&b).await;
	unlearned.script(&b, false, None);
	let thread = test_root(async |outside| b.f.store.task(outside, &TEST_FIXTURE, b.task).await)
		.await
		.unwrap()
		.thread_id;
	let allow = async |daily_calls: i64| {
		let path = format!("/api/threads/{thread}/memory/learning");
		let (status, current) = common::get(&b.app, &b.token, &path).await;
		assert_eq!(status, 200, "{current}");
		let update = json!({
			"expected_revision":current["revision"],
			"selection":current["selection"],
			"dreaming":{
				"scope":"personal","expected_revision":current["dreaming"]["revision"],
				"enabled":true,"daily_calls":daily_calls
			}
		});
		let (status, saved) = common::request(&b.app, &b.token, "PUT", &path, update).await;
		assert_eq!(status, 200, "{saved}");
	};
	if allowance {
		allow(1).await;
		sqlx::query(
			"INSERT INTO memory_dreaming_usage (id, tenant, owner, day_number, calls) \
			 SELECT gen_random_uuid(), tenant, owner, $1, daily_calls \
			 FROM memory_dreaming_routes WHERE owner LIKE 'subject:%'",
		)
		.bind(chrono::Utc::now().timestamp().div_euclid(86400))
		.execute(&pool)
		.await
		.unwrap();
	} else {
		exhaust_tenant_budget(&pool).await;
	}

	// Act
	aidash_server::semantic::worker::sweep(&b.f.store)
		.await
		.unwrap();

	// Assert
	let refused: Vec<(String, Option<String>, Time, Time)> = sqlx::query_as(
		"SELECT state, last_error, next_attempt, updated_at FROM memory_engine_jobs",
	)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert!(refused.len() > 1, "{refused:?}");
	for (state, error, next, settled) in refused {
		assert_eq!(state, "pending");
		if allowance {
			assert_eq!(error.as_deref(), Some("allowance_exhausted"));
			let tomorrow = settled.date_naive().succ_opt().unwrap();
			assert_eq!(next, tomorrow.and_hms_opt(0, 0, 0).unwrap().and_utc());
		} else {
			assert_eq!(error.as_deref(), Some("budget_exhausted"));
			assert!(next - settled > chrono::Duration::minutes(59), "{next}");
		}
	}
	if allowance {
		// Act
		allow(8).await;
		aidash_server::semantic::worker::sweep(&b.f.store)
			.await
			.unwrap();

		// Assert
		for extraction in [Extraction::Closing, Extraction::VersionedSource] {
			let (_, state, _) = unlearned.job(&pool, extraction).await;
			assert_eq!(state, "complete", "{extraction:?}");
		}
	}
	b.close().await;
}

/// #1823, ADR 0224: Closing Extraction holds no database transaction while
/// its model answers, so a Run step can lock the Run and its Thread
/// meanwhile. A worker that lost its claim during the call publishes nothing
/// more, and the next claimant replays the recorded answers without another
/// provider request or a duplicate fact. If the Run moved on during the call,
/// the stale answer is not published: the job retries, and its next attempt
/// checks the Run again before any model call.
#[rstest::rstest]
#[case::claim_kept(false, false, false)]
#[case::claim_lost(true, false, false)]
#[case::claim_lost_on_a_later_part(true, true, false)]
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
	let task = aidash_server::database::test_root(async |outside| {
		b.f.store.task(outside, &TEST_FIXTURE, b.task).await
	})
	.await
	.unwrap();
	b.enable_hosted_memory(task.thread_id).await;
	let run = b.delegate(b.task).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	b.script(&[(
		"small-read",
		"file_read",
		json!({"file_id":b.files[0]["file_id"],"representation":"text","max_bytes":512}),
	)]);
	complete(&b.f, run.id).await;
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

	// The gate signals entry while other short transactions may still be
	// finishing. Observe both locks after the same interval used to detect
	// idle transactions. The provider cannot answer until we release it.
	tokio::time::sleep(Duration::from_millis(700)).await;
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
		exhaust_tenant_budget(&pool).await;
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
		assert!(episode_facts(&pool).await.is_empty());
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
		assert!(episode_facts(&pool).await.is_empty());
		b.close().await;
		return;
	}
	if !lose_claim {
		assert_eq!(job_claim(&pool, job).await.0, "complete");
		assert_eq!(episode_facts(&pool).await, all);
		b.close().await;
		return;
	}
	assert_eq!(
		job_claim(&pool, job).await,
		("running".to_owned(), Some(taken_over)),
		"a worker without the claim settles nothing"
	);
	// The Episode is published once, with every part, or not at all.
	assert!(episode_facts(&pool).await.is_empty());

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
		episode_facts(&pool).await,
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
	let task = aidash_server::database::test_root(async |outside| {
		b.f.store.task(outside, &TEST_FIXTURE, b.task).await
	})
	.await
	.unwrap();
	b.enable_hosted_memory(task.thread_id).await;
	let run = b.delegate(b.task).await;
	let pool = b.f.store.pool.fixture_driver().clone();
	let (seq, job) = read_and_close(&b, run.id).await;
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
	assert!(!episode_facts(&pool).await.contains(&fact.to_owned()));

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
	let thread = aidash_server::database::test_root(async |outside| {
		b.f.store.task(outside, &TEST_FIXTURE, b.task).await
	})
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
	assert!(
		episode_facts(&pool).await.is_empty(),
		"no answer is authorized yet"
	);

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
	assert_eq!(episode_facts(&pool).await, [reworded, two]);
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

#[rstest::rstest]
#[tokio::test]
async fn memory_duty_learns_a_drive_publication_without_a_run_and_follows_deletion(
	#[future(awt)]
	#[from(common::runtime)]
	runtime: RuntimeFixture,
	#[future(awt)] scripted_model: ScriptedModel,
) {
	let b = Batching::new(runtime, scripted_model, 1).await;
	let task = aidash_server::database::test_root(async |outside| {
		b.f.store.task(outside, &TEST_FIXTURE, b.task).await
	})
	.await
	.unwrap();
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
	assert!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);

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
	let worker_pool =
		aidash_server::database::runtime::connect(&common::with_login(&b.url, "aidash_worker"), 10)
			.await
			.unwrap()
			.into_postgres()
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
	let pool = b.f.store.pool.fixture_driver();
	let active_episodes = || {
		sqlx::query_as::<_, (Uuid, i64, String, Value)>(
			"SELECT d.id, d.revision, d.body, s.metadata \
			 FROM memory_documents d \
			 JOIN memory_document_sources l \
			   ON l.tenant = d.tenant AND l.document_id = d.id AND l.document_revision = d.revision \
			 JOIN memory_sources s \
			   ON s.tenant = l.tenant AND s.id = l.source_id \
			 WHERE d.doc_kind = 'episode' AND NOT d.revoked AND position($1 in d.body) > 0 \
			   AND s.source_kind = 'drive' \
			 ORDER BY d.id",
		)
		.bind(fact)
		.fetch_all(pool)
	};
	let listed = active_episodes().await.unwrap();
	assert_eq!(
		listed.len(),
		1,
		"expected one active Drive episode: {listed:?}"
	);
	let source = &listed[0].3["source"];
	assert_eq!(source["kind"], "drive_file", "{source}");
	assert_eq!(source["file"]["drive_id"], published["version"]["drive_id"]);
	assert_eq!(source["file"]["version"], published["version"]["version"]);
	assert!(
		aidash_server::database::test_root(async |outside| b
			.f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);

	// Model usage and episode publication are durable before the worker settles a
	// claim. Recreate that crash boundary and let the normal sweep reclaim it.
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
	let replayed = active_episodes().await.unwrap();
	assert_eq!(replayed, listed);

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
	let after = active_episodes().await.unwrap();
	assert!(
		after.is_empty(),
		"a deletion must revoke the episode before another worker sweep: {after:?}"
	);
	b.close().await;
}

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
	let finished = aidash_server::database::test_root(async |outside| {
		b.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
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
