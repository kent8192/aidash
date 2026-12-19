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
					let message = {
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
					let finish = if message.get("tool_calls").is_some() {
						"tool_calls"
					} else {
						"stop"
					};
					async move {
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
}

#[rstest::fixture]
async fn scripted_model(
	scripted_responses: Responses,
	captured_requests: Requests,
	#[from(scripted_model_router)]
	#[with(scripted_responses.clone(), captured_requests.clone())]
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
			after.error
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
			ContextEvent::Tool { call, result, .. } => {
				Some((call.id.clone(), call.name.clone(), result.clone()))
			}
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
			journal[index].result.as_ref(),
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
		Alias, Expr, ExprTrait as _, LockType, PostgresQueryBuilder, Query,
		QueryStatementBuilder as _,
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
	let pool = b.f.store.pool.fixture_driver().clone();
	let mut reader = pool.begin().await.unwrap();
	sqlx::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("core_execution_scopes"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(area)))
			.lock(LockType::Share)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *reader)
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
				"UPDATE task_executions SET lease_until = CURRENT_TIMESTAMP - INTERVAL '1 second' WHERE id = $1",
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
		sqlx::query(
			"UPDATE task_executions SET phase = 'COMPLETED', lease_owner = NULL, lease_until = NULL WHERE id = $1",
		)
		.bind(run.id)
		.execute(b.f.store.pool.fixture_driver())
		.await
		.unwrap();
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
					assert_ne!(after.phase(), RunPhase::Failed, "{:?}", after.error);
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
