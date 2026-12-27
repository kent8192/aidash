//! Preinstalled Page reading (ADR 0187), the URL intents a
//! person attaches to an input (ADR 0052, and the surviving rule of ADR 0037
//! that a pasted URL is a request and never an approval), and PDF text read
//! only in a bounded child of the `aidash` binary (ADR 0053).
//!
//! Pages are served by `msw` workers on loopback. The page reader refuses
//! loopback by design, so these tests permit each worker's origin through the
//! `test-support` seam of `aidash_integrations::research::test_support`.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_integrations::research::test_support;
use aidash_server::{
	authorization::Authorization, domain::Run, federation::Federation, harness::Harness,
	registry::EntityRef,
};
use common::*;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, Once};
use uuid::Uuid;
#[path = "support/fixtures.rs"]
mod common;

const PAGE_READING: &str = "aidash.research.page.fetch";
const PAGE_TOOL: &str = "research_fetch";

/// Turn page reading on for this process, with PDFs parsed by a child of
/// the real `aidash` binary rather than of this test harness. Every test of
/// this target wants it on, so the order of tests does not matter.
fn page_reading_on() {
	static CONFIGURE: Once = Once::new();
	CONFIGURE.call_once(|| {
		test_support::use_pdf_child(env!("CARGO_BIN_EXE_aidash").into());
		aidash_server::research::configure(
			&serde_json::from_value(json!({"page_reading": true})).unwrap(),
			&reinhardt::conf::settings::profile::Profile::Development,
		)
		.unwrap();
	});
}

/// A model that calls page reading once per planned input and then answers.
#[derive(Clone, Default)]
struct Model {
	plan: Arc<Mutex<Vec<Value>>>,
	requests: Arc<Mutex<Vec<Value>>>,
	web_request: Arc<Mutex<bool>>,
}

impl Model {
	fn reply(&self, body: Value) -> MockResponse {
		self.requests.lock().unwrap().push(body.clone());
		let alias = if *self.web_request.lock().unwrap() {
			"web_request"
		} else {
			PAGE_TOOL
		};
		let context = captured_context(&body);
		let results = context["history"].as_array().unwrap();
		let described = results.iter().find(|item| item["call"]["id"] == "describe");
		let count = results
			.iter()
			.filter(|item| {
				item["call"]["id"]
					.as_str()
					.is_some_and(|id| id.starts_with("call-"))
			})
			.count();
		let plan = self.plan.lock().unwrap().clone();
		let message = match plan.get(count) {
			Some(_) if described.is_none() => {
				json!({"role":"assistant","content":null,"tool_calls":[{
					"id":"describe","type":"function","function":{"name":"capability_describe","arguments":json!({"alias":alias}).to_string()}
				}]})
			}
			Some(_) if !results.iter().any(|item| item["call"]["id"] == "load") => {
				let description = &described.unwrap()["result"];
				let digest = described_digest(description);
				json!({"role":"assistant","content":null,"tool_calls":[{
					"id":"load","type":"function","function":{"name":"capability_load","arguments":json!({"alias":alias,"digest":digest}).to_string()}
				}]})
			}
			Some(arguments) => json!({"role":"assistant","content":null,"tool_calls":[{
				"id":format!("call-{count}"),"type":"function",
				"function":{"name":alias,"arguments":arguments.to_string()}
			}]}),
			None => json!({"role":"assistant","content":"Read the pages"}),
		};
		let finish = if message.get("tool_calls").is_some() {
			"tool_calls"
		} else {
			"stop"
		};
		MockResponse::json(json!({
			"choices":[{"index":0,"finish_reason":finish,"message":message}],
			"usage":{"prompt_tokens":1,"completion_tokens":1}
		}))
	}
}

fn described_digest(description: &Value) -> &str {
	assert_eq!(
		description["status"], "done",
		"capability_describe did not complete: {description}"
	);
	description["data"]["digest"]
		.as_str()
		.unwrap_or_else(|| panic!("capability_describe did not return a digest: {description}"))
}

fn describe_chat_request(alias: &str, description: Value) -> Value {
	let envelope = json!({
		"source": "tool",
		"provenance": {"invocation": "describe"},
		"revision": null,
		"trust": "data",
		"content": description,
	});
	json!({
		"messages": [
			{
				"role": "assistant",
				"content": null,
				"tool_calls": [{
					"id": "describe",
					"type": "function",
					"function": {
						"name": "capability_describe",
						"arguments": json!({"alias": alias}).to_string(),
					}
				}]
			},
			{
				"role": "tool",
				"tool_call_id": "describe",
				"content": envelope.to_string(),
			}
		]
	})
}

fn scripted_describe_model(alias: &str) -> Model {
	let model = Model::default();
	*model.plan.lock().unwrap() = vec![json!({"url": "https://example.test/page"})];
	*model.web_request.lock().unwrap() = alias == "web_request";
	model
}

#[tokio::test]
async fn a_described_capability_uses_its_typed_result_digest() {
	let client = reqwest::Client::new();
	for (alias, digest) in [
		(
			"research_fetch",
			"sha256:159fd5823ed855eeb0d0d455b6831e92cfb032f9d140e2a73f3a617e501ea1dc",
		),
		(
			"web_request",
			"sha256:96498141b12eb4183395a28d6b56d79f07e2037cec0641f5a24df93f41039f2f",
		),
	] {
		let model = scripted_describe_model(alias);
		let server = MockServiceWorker::new();
		{
			let model = model.clone();
			server.handle(
				rest::post("/v1/chat/completions")
					.respond_with(move |request| model.reply(request.body_json().unwrap())),
			);
		}
		server.start().await;
		let description = json!({"status":"done","data":{"alias":alias,"digest":digest}});
		let response = client
			.post(format!("{}/v1/chat/completions", server.url()))
			.json(&describe_chat_request(alias, description))
			.send()
			.await
			.unwrap();
		assert_eq!(response.status(), reqwest::StatusCode::OK);
		let body: Value = response.json().await.unwrap();
		let call = &body["choices"][0]["message"]["tool_calls"][0];
		assert_eq!(call["id"], "load");
		assert_eq!(call["function"]["name"], "capability_load");
		let arguments: Value =
			serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
		assert_eq!(arguments, json!({"alias": alias, "digest": digest}));
		server.verify();
	}
}

#[test]
#[should_panic(expected = "capability_describe did not complete")]
fn a_waiting_description_does_not_supply_a_load_digest() {
	let model = scripted_describe_model("research_fetch");
	let description = json!({"status":"waiting","data":{"digest":"sha256:not-complete"}});
	let _: MockResponse = model.reply(describe_chat_request("research_fetch", description));
}

#[test]
#[should_panic(expected = "capability_describe did not return a digest")]
fn a_completed_description_without_digest_is_not_loaded() {
	let model = scripted_describe_model("research_fetch");
	let description = json!({"status":"done","data":{}});
	let _: MockResponse = model.reply(describe_chat_request("research_fetch", description));
}

struct World {
	f: Federation,
	app: TestApplication,
	token: String,
	thread: Uuid,
	model: Model,
	_model_server: MockServiceWorker,
	_page_origin: test_support::LoopbackOrigin,
	pages: MockServiceWorker,
	url: String,
	schema: String,
}

impl World {
	fn page(&self, path: &str) -> String {
		format!("{}{path}", self.pages.url())
	}

	async fn close(self) {
		let (f, url, schema) = (self.f.clone(), self.url.clone(), self.schema.clone());
		drop(self);
		cleanup(f, &url, &schema).await;
	}
}

/// Both Agents keep the default File tools so the Thread endpoint can give
/// them a Working Area. Only `research` binds page reading 2.0.0.
async fn world(fixture: ApplicationFixture, approval: bool) -> World {
	page_reading_on();
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;

	let pages = MockServiceWorker::new();
	pages.start().await;
	let page_origin = test_support::permit_origin_of(&pages.url());

	let model = Model::default();
	let model_server = MockServiceWorker::new();
	{
		let model = model.clone();
		model_server.handle(
			rest::post("/v1/chat/completions")
				.respond_with(move |request| model.reply(request.body_json().unwrap())),
		);
	}
	model_server.start().await;
	let endpoint = model_server.url();
	f.store.keyless.permit_origin_of(&endpoint).unwrap();

	let mut policy = policy(f.config.deployment.as_str());
	if approval {
		require_tool_call_approval(&mut policy);
	}
	let plain = aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
		"plain",
		"1.0.0",
	);
	policy["subjects"][plain] =
		json!({"kind":"agent","node":aidash_domain::nodes::NodeName::derived("acme")});
	tenant_root(&f, "acme").await;
	let (status, snapshot) = request(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":0,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "initial policy: {snapshot}");

	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let authorization = Authorization {
		pool: f.store.pool.clone(),
	};
	let approve = async |id: &str, version: &str| {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			authorization
				.set_catalog(
					outside,
					"acme",
					&aidash_domain::nodes::NodeName::derived("acme"),
					&EntityRef {
						id: id.into(),
						version: version.into(),
					},
					0,
					true,
					"deployment_administrator",
				)
				.await
		}))
		.await
		.unwrap();
	};
	let version = aidash_domain::tool::providers::PAGE_READING_VERSION;
	let page_reading = json!({"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":PAGE_READING,"version":version},"narrow":{}});
	let web_request = json!({"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"aidash.web_request","version":"1.0.0"}});
	for (kind, id, config) in [
		(
			"model",
			"model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":format!("{endpoint}/v1"),"context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
		),
		(
			"agent",
			"research",
			json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Read what you are asked to read","exposure":{"version":"deferred@1"},"bindings":[page_reading,web_request]}),
		),
		(
			"agent",
			"plain",
			json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Answer questions about this Workspace","bindings":[]}),
		),
	] {
		let entry = json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"fixture"},"capabilities":[],"languages":["en"],"schema":{"type":"object"},"config":config});
		aidash_server::database::test_root(async |outside| {
			f.registry
				.register(outside, &tenant, serde_json::from_value(entry).unwrap())
				.await
		})
		.await
		.unwrap();
		approve(id, "1.0.0").await;
	}
	let token = subject_credential(&f.store, "acme", "alice").await;
	let (status, thread) = request(
		&app,
		&token,
		"POST",
		"/api/threads",
		json!({
			"title":"Reading","request":"Reading","target_kind":"node",
			"target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}
		}),
	)
	.await;
	assert_eq!(status, 200, "{thread}");
	World {
		thread: Uuid::parse_str(thread["id"].as_str().unwrap()).unwrap(),
		f,
		app,
		token,
		model,
		_model_server: model_server,
		_page_origin: page_origin,
		pages,
		url,
		schema,
	}
}

/// Start a Run of `agent` in the World's Thread through the HTTP API, asking
/// it to read `pages`.
async fn start(world: &World, agent: &str, description: &str, pages: &[String]) -> (u16, Value) {
	request(
		&world.app,
		&world.token,
		"POST",
		&format!("/api/threads/{}/agents/{agent}/executions", world.thread),
		json!({"idempotency_key":Uuid::new_v4(),"agent_version":"1.0.0","title":"Read","description":description,"read_pages":pages}),
	)
	.await
}

async fn intent_rows(world: &World) -> Vec<(Option<String>, Value, String)> {
	sqlx::query_as("SELECT input_key, pages, requested_by FROM url_intents ORDER BY created_at")
		.fetch_all(world.f.store.pool.fixture_driver())
		.await
		.unwrap()
}

async fn only_run(world: &World) -> Run {
	let mut runs = aidash_server::database::test_root(async |outside| {
		world.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert_eq!(runs.len(), 1, "one Run was admitted");
	runs.remove(0)
}

async fn step_until(world: &World, run: Uuid, mut done: impl FnMut(&Run) -> bool) -> Run {
	let harness = Harness {
		federation: world.f.clone(),
	};
	for _ in 0..60 {
		harness.worker_once().await.unwrap();
		let current = aidash_server::database::test_root(async |outside| {
			world.f.store.run(outside, &TEST_FIXTURE, run).await
		})
		.await
		.unwrap();
		if done(&current) {
			return current;
		}
		assert!(
			!current.phase().is_terminal(),
			"Run stopped at {}: {:?}",
			current.phase().as_str(),
			current.causes
		);
	}
	let current = aidash_server::database::test_root(async |outside| {
		world.f.store.run(outside, &TEST_FIXTURE, run).await
	})
	.await
	.unwrap();
	panic!(
		"the Run did not reach the expected state: phase={} error={:?} state={:?}",
		current.phase().as_str(),
		current.causes,
		current.state
	);
}

/// The recorded result of each page reading call of `run`, in order.
fn page_results(run: &Run) -> Vec<Value> {
	run.context
		.events()
		.filter_map(|event| match event {
			aidash_domain::context::ContextEvent::Tool { call, result, .. }
				if call.name == PAGE_TOOL =>
			{
				Some(common::tool_receipt(result))
			}
			_ => None,
		})
		.collect()
}

fn error_code(result: &Value) -> &str {
	assert_eq!(result["status"], "error", "{result}");
	result["error"]["code"].as_str().unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn a_preinstalled_page_read_loads_and_runs_without_approvals(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	// Arrange
	let world = world(fixture, true).await;
	world.pages.handle(
		rest::get("/guide")
			.respond(
				MockResponse::text(
					"<html><head><meta charset=utf-16><title>Field guide</title></head><body><p>Café &#x2615;</p><script>secret()</script><p>Beta &amp; gamma</p></body></html>",
				)
				.with_header("content-type", "text/html"),
			),
	);
	let guide = world.page("/guide");
	*world.model.plan.lock().unwrap() = vec![json!({"url":guide})];
	let description = "Summarize the guide";

	// Act: the person pastes the page with the Run's first input.
	let (status, area) = start(
		&world,
		"research",
		description,
		std::slice::from_ref(&guide),
	)
	.await;

	// Assert: the URL intent is stored beside the input, never in its text.
	assert_eq!(status, 200, "{area}");
	let run = only_run(&world).await;
	let rows = intent_rows(&world).await;
	assert_eq!(rows, vec![(None, json!([guide]), "alice".to_owned())]);
	let task = aidash_server::database::test_root(async |outside| {
		world
			.f
			.store
			.task(outside, &TEST_FIXTURE, run.task_id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(task.description, description);

	let finished = step_until(&world, run.id, |run| run.phase().as_str() == "COMPLETED").await;
	assert!(awaited_tool_call(&finished).is_none());
	let first = world.model.requests.lock().unwrap()[0].to_string();
	assert!(
		first.contains(aidash_domain::research::intent::URL_INTENT_INSTRUCTION)
			&& first.contains(&guide),
		"the first step renders the URL intent: {first}"
	);
	let (status, inbox) = request(
		&world.app,
		&world.token,
		"GET",
		"/api/capabilities/approvals?state=pending&role=approver",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{inbox}");
	assert!(inbox["items"].as_array().unwrap().is_empty(), "{inbox}");
	world.pages.calls_to("/guide").assert_count(1);
	let [result] = page_results(&finished).try_into().unwrap();
	assert_eq!(result["status"], "ok", "{result}");
	assert_eq!(result["data"]["title"], "Field guide");
	assert_eq!(result["data"]["text"], "Café ☕\nBeta & gamma\n");
	assert_eq!(result["data"]["parts"], 1);
	let last = world
		.model
		.requests
		.lock()
		.unwrap()
		.last()
		.unwrap()
		.to_string();
	assert!(last.contains("Beta & gamma"), "{last}");
	assert!(!last.contains("secret()"), "scripts never reach the model");
	world.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn url_intents_are_refused_without_page_reading_or_with_an_unusable_address(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	// Arrange
	let world = world(fixture, true).await;
	let page = world.page("/a");
	let too_many: Vec<String> = (0..6).map(|n| world.page(&format!("/{n}"))).collect();

	// Act
	let without_reading = start(&world, "plain", "Read it", std::slice::from_ref(&page)).await;
	let refused = [
		start(&world, "research", "Read it", &too_many).await,
		start(&world, "research", "Read it", &[page.clone(), page.clone()]).await,
		start(&world, "research", "Read it", &[format!("{page}#top")]).await,
		start(
			&world,
			"research",
			"Read it",
			&["ftp://example.com/a".into()],
		)
		.await,
		start(
			&world,
			"research",
			"Read it",
			&["http://user:secret@example.com/".into()],
		)
		.await,
	];

	// Assert: nothing is admitted and no page is ever requested.
	assert_eq!(without_reading.0, 400, "{}", without_reading.1);
	assert!(
		without_reading.1.to_string().contains("INVALID_URL_INTENT"),
		"{}",
		without_reading.1
	);
	for (status, body) in &refused {
		assert_eq!(*status, 400, "{body}");
		assert!(body.to_string().contains("INVALID_URL_INTENT"), "{body}");
	}
	assert!(intent_rows(&world).await.is_empty());
	assert!(
		aidash_server::database::test_root(async |outside| world
			.f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	assert!(world.pages.all_calls().is_empty());
	world.close().await;
}

#[rstest::rstest]
#[case("GET", false)]
#[case("POST", true)]
#[tokio::test]
async fn web_request_uses_method_approval_and_stores_the_response(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
	#[case] method: &str,
	#[case] effect: bool,
) {
	let world = world(fixture, true).await;
	*world.model.web_request.lock().unwrap() = true;
	let marker = "Web request result saved by the Run";
	world
		.pages
		.handle(rest::get("/web").respond(MockResponse::text(marker)));
	world
		.pages
		.handle(rest::post("/web").respond(MockResponse::text(marker)));
	let url = world.page("/web");
	*world.model.plan.lock().unwrap() = vec![json!({"method":method,"url":url})];
	if effect {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			Authorization {
				pool: world.f.store.pool.clone(),
			}
			.set_catalog(
				outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&EntityRef {
					id: "aidash.web_request".into(),
					version: "1.0.0".into(),
				},
				0,
				true,
				"deployment_administrator",
			)
			.await
		}))
		.await
		.unwrap();
	}
	let (status, response) = start(&world, "research", "Request the resource", &[]).await;
	assert_eq!(status, 200, "{response}");
	let run = only_run(&world).await;
	if effect {
		let waiting = step_until(&world, run.id, |run| awaited_tool_call(run).is_some()).await;
		let (approval, call) = awaited_tool_call(&waiting).unwrap();
		assert_eq!(call.name, "web_request");
		assert_eq!(call.arguments, json!({"method":method,"url":url}));
		world.pages.calls_to("/web").assert_not_called();
		let (status, response) =
			decide_tool_call(&world.app, &world.token, approval, "allow_once").await;
		assert_eq!(status, 200, "{response}");
	}
	let finished = step_until(&world, run.id, |run| run.phase().as_str() == "COMPLETED").await;
	world.pages.calls_to("/web").assert_count(1);
	let result = finished
		.context
		.events()
		.find_map(|event| match event {
			aidash_domain::context::ContextEvent::Tool { call, result, .. }
				if call.name == "web_request" =>
			{
				Some(common::tool_receipt(result))
			}
			_ => None,
		})
		.expect("Web request in the Run's context");
	assert_eq!(result["http_status"], 200, "{result}");
	assert_eq!(result["text"], marker);
	assert_eq!(result["body"]["bytes"], marker.len());
	let file = result["body"]["file_id"]
		.as_str()
		.unwrap()
		.parse::<Uuid>()
		.unwrap();
	let bytes: i64 = sqlx::query_scalar("SELECT size FROM core_objects WHERE id = $1")
		.bind(file)
		.fetch_one(world.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(bytes as usize, marker.len());
	world.close().await;
}

#[tokio::test]
async fn web_request_rechecks_the_destination_before_a_redirect_connection() {
	let first = MockServiceWorker::new();
	let blocked = MockServiceWorker::new();
	blocked.handle(rest::get("/private").respond(MockResponse::text("private")));
	blocked.start().await;
	first.handle(
		rest::get("/redirect").respond(
			MockResponse::empty()
				.with_status(302)
				.with_header("location", format!("{}/private", blocked.url())),
		),
	);
	first.start().await;
	let url = format!("{}/redirect", first.url());
	let _public_fixture = test_support::permit_origin_of(&first.url());
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				aidash_integrations::web_request::send(outside, "GET", &url, None, |_, _| async {
					Ok(())
				})
				.await
				.map(|_| ())
			},
		))
		.await;
	assert!(
		matches!(&result, Err(error) if error.is_forbidden()),
		"{result:?}"
	);
	first.calls_to("/redirect").assert_count(1);
	blocked.calls_to("/private").assert_not_called();
}

#[tokio::test]
async fn web_request_stops_after_ten_redirects() {
	let server = MockServiceWorker::new();
	let hops = aidash_integrations::web_request::MAX_REDIRECTS + 1;
	for hop in 0..=hops {
		let path = format!("/hop/{hop}");
		server.handle(
			rest::get(path.as_str()).respond(
				MockResponse::empty()
					.with_status(302)
					.with_header("location", format!("/hop/{}", hop + 1)),
			),
		);
	}
	server.start().await;
	let _public_fixture = test_support::permit_origin_of(&server.url());
	let url = format!("{}/hop/0", server.url());
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				aidash_integrations::web_request::send(outside, "GET", &url, None, |_, _| async {
					Ok(())
				})
				.await
				.map(|_| ())
			},
		))
		.await;
	assert!(
		matches!(
			&result,
			Err(aidash_application::Error::ToolRefused(refusal))
				if matches!(
					**refusal,
					aidash_domain::tool::ReceiptRefusal::Outside(
						aidash_domain::tool::outside::OutsideRefusal::WebTooManyRedirects
					)
				)
		),
		"{result:?}"
	);
	let last = format!("/hop/{}", hops - 1);
	let beyond = format!("/hop/{hops}");
	server.calls_to(last.as_str()).assert_count(1);
	server.calls_to(beyond.as_str()).assert_not_called();
}

/// Run the planned reads through the model and the worker, then inspect the
/// tool results in the persisted Context Journal.
async fn read<const N: usize>(world: &World, inputs: [Value; N]) -> [Value; N] {
	*world.model.plan.lock().unwrap() = Vec::from(inputs);
	let description = format!("Read about {}", world.page("/mentioned-in-text"));
	let (status, area) = start(world, "research", &description, &[]).await;
	assert_eq!(status, 200, "{area}");
	assert!(intent_rows(world).await.is_empty());
	let run = only_run(world).await.id;
	let finished = step_until(world, run, |run| run.phase().as_str() == "COMPLETED").await;
	let requests = world.model.requests.lock().unwrap();
	assert_eq!(requests.len(), N + 3);
	assert!(
		requests.iter().all(|request| {
			!request
				.to_string()
				.contains(aidash_domain::research::intent::URL_INTENT_INSTRUCTION)
		}),
		"a Run with no URL intent receives no URL intent instruction"
	);
	page_results(&finished).try_into().unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn a_page_read_follows_a_same_host_redirect_and_refuses_the_others(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	// Arrange
	let world = world(fixture, false).await;
	let pages = &world.pages;
	let origin = pages.url();
	let port = reqwest::Url::parse(&origin).unwrap().port().unwrap();
	pages.handle(
		rest::get("/moved").respond(
			MockResponse::empty()
				.with_status(302)
				.with_header("location", "/final#part"),
		),
	);
	pages.handle(rest::get("/final").respond(MockResponse::text("Arrived after one hop")));
	// The same worker under another host name: a redirect there is refused
	// before any request is sent.
	pages.handle(
		rest::get("/elsewhere").respond(
			MockResponse::empty()
				.with_status(301)
				.with_header("location", format!("http://localhost:{port}/landing")),
		),
	);
	pages.handle(rest::get("/landing").respond(MockResponse::text("must not be read")));
	// The same host on a port no one permitted is admitted again and refused.
	let blocked = MockServiceWorker::new();
	blocked.start().await;
	blocked.handle(rest::get("/admin").respond(MockResponse::text("must not be read")));
	let private_url = format!("{}/admin", blocked.url());
	pages.handle(
		rest::get("/private").respond(
			MockResponse::empty()
				.with_status(307)
				.with_header("location", &private_url),
		),
	);
	for hop in 0..5 {
		pages.handle(
			rest::get(format!("/loop{hop}").as_str()).respond(
				MockResponse::empty()
					.with_status(302)
					.with_header("location", format!("/loop{}", hop + 1)),
			),
		);
	}
	pages.handle(rest::get("/broken").respond(MockResponse::empty().with_status(302)));

	// Act
	let [
		followed,
		cross_host,
		unpermitted,
		looping,
		without_location,
		direct,
	] = read(
		&world,
		[
			json!({"url":world.page("/moved")}),
			json!({"url":world.page("/elsewhere")}),
			json!({"url":world.page("/private")}),
			json!({"url":world.page("/loop0")}),
			json!({"url":world.page("/broken")}),
			json!({"url":private_url}),
		],
	)
	.await;

	// Assert
	assert_eq!(followed["status"], "ok", "{followed}");
	assert_eq!(followed["data"]["url"], world.page("/final"));
	assert_eq!(followed["data"]["text"], "Arrived after one hop\n");
	assert_eq!(error_code(&cross_host), "cross_host_redirect");
	pages.calls_to("/landing").assert_not_called();
	assert_eq!(error_code(&unpermitted), "non_public_destination");
	assert_eq!(error_code(&looping), "provider_request_rejected");
	// The initial request and three redirects; the fourth is never followed.
	assert_eq!(
		(0..5)
			.map(|hop| pages.calls_to(format!("/loop{hop}").as_str()).count())
			.collect::<Vec<_>>(),
		[1, 1, 1, 1, 0]
	);
	assert_eq!(error_code(&without_location), "provider_response_invalid");
	assert_eq!(error_code(&direct), "non_public_destination");
	blocked.calls_to("/admin").assert_not_called();
	world.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_page_read_is_bounded_by_size_media_type_and_parts(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	// Arrange
	let world = world(fixture, false).await;
	let pages = &world.pages;
	// More than the 4 MiB a text page may take.
	pages.handle(rest::get("/huge").respond(MockResponse::text("x".repeat(4 * 1024 * 1024 + 1))));
	pages.handle(
		rest::get("/image")
			.respond(MockResponse::text("GIF89a").with_header("content-type", "image/gif")),
	);
	pages.handle(rest::get("/busy").respond(MockResponse::text("later").with_status(503)));
	pages.handle(rest::get("/missing").respond(MockResponse::text("gone").with_status(404)));
	pages.handle(rest::get("/binary").respond(
		MockResponse::text("not a pdf").with_header("content-type", "application/octet-stream"),
	));
	pages.handle(rest::get("/blank").respond(MockResponse::text("   \n\t\n")));
	pages.handle(
		rest::get("/latin").respond(
			MockResponse::text("caf\u{e9}")
				.with_header("content-type", "text/plain; charset=x-unknown"),
		),
	);
	// About 40 KiB of text: three parts of at most 16 KiB.
	let long = (0..400)
		.map(|n| format!("Line {n:03} {}", "lorem ipsum ".repeat(8)))
		.collect::<Vec<_>>()
		.join("\n");
	// ADR 0138: a publisher can replace a multi-part page between calls.
	let reads = std::sync::atomic::AtomicUsize::new(0);
	pages.handle(rest::get("/long").respond_with(move |_| {
		if reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
			MockResponse::text(long.clone())
		} else {
			MockResponse::text("Updated one-part edition")
		}
	}));

	// Act
	let [
		huge,
		image,
		busy,
		missing,
		binary,
		blank,
		unknown_charset,
		second,
		beyond,
	] = read(
		&world,
		[
			json!({"url":world.page("/huge")}),
			json!({"url":world.page("/image")}),
			json!({"url":world.page("/busy")}),
			json!({"url":world.page("/missing")}),
			json!({"url":world.page("/binary")}),
			json!({"url":world.page("/blank")}),
			json!({"url":world.page("/latin")}),
			json!({"url":world.page("/long"),"part":2}),
			json!({"url":world.page("/long"),"part":2}),
		],
	)
	.await;

	// Assert
	assert_eq!(error_code(&huge), "response_too_large");
	assert_eq!(error_code(&image), "unsupported_media");
	assert_eq!(error_code(&busy), "provider_unavailable");
	assert_eq!(error_code(&missing), "provider_request_rejected");
	assert_eq!(error_code(&binary), "unsupported_media");
	assert_eq!(error_code(&blank), "extraction_failed");
	assert_eq!(error_code(&unknown_charset), "unsupported_media");
	assert_eq!(second["status"], "ok", "{second}");
	assert_eq!(second["data"]["part"], 2);
	assert_eq!(second["data"]["parts"], 3);
	assert!(second["data"]["text"].as_str().unwrap().len() <= 16 * 1024);
	assert!(
		!second["data"]["text"]
			.as_str()
			.unwrap()
			.contains("Line 000")
	);
	assert_eq!(error_code(&beyond), "no_such_part");
	// Every call read the page again.
	assert_eq!(pages.calls_to("/long").count(), 2);
	world.close().await;
}

/// A PDF of uncompressed Helvetica text pages. A page with no lines carries no
/// text. Offsets in the cross-reference table are exact.
fn text_pdf(pages: &[&[&str]]) -> String {
	let mut objects = vec![
		"<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
		String::new(),
		"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
			.to_owned(),
	];
	let mut kids = Vec::new();
	for lines in pages {
		let mut content = String::from("BT /F1 12 Tf 72 720 Td 14 TL");
		for line in *lines {
			content.push_str(&format!(" ({line}) Tj T*"));
		}
		content.push_str(" ET");
		let page = objects.len() + 1;
		kids.push(format!("{page} 0 R"));
		objects.push(format!(
			"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
			page + 1
		));
		objects.push(format!(
			"<< /Length {} >>\nstream\n{content}\nendstream",
			content.len()
		));
	}
	objects[1] = format!(
		"<< /Type /Pages /Kids [{}] /Count {} >>",
		kids.join(" "),
		pages.len()
	);
	// UTF-16BE title "実験", encoded as a PDF hexadecimal string.
	let info = objects.len() + 1;
	objects.push("<< /Title <FEFF5B9F9A13> >>".to_owned());
	let mut out = String::from("%PDF-1.7\n");
	let mut offsets = Vec::new();
	for (index, object) in objects.iter().enumerate() {
		offsets.push(out.len());
		out.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
	}
	let xref = out.len();
	out.push_str(&format!(
		"xref\n0 {}\n0000000000 65535 f \n",
		objects.len() + 1
	));
	for offset in offsets {
		out.push_str(&format!("{offset:010} 00000 n \n"));
	}
	out.push_str(&format!(
		"trailer\n<< /Size {} /Root 1 0 R /Info {info} 0 R >>\nstartxref\n{xref}\n%%EOF\n",
		objects.len() + 1
	));
	out
}

fn pdf_response(body: impl Into<String>) -> MockResponse {
	MockResponse::text(body).with_header("content-type", "application/pdf")
}

#[rstest::rstest]
#[tokio::test]
async fn a_pdf_is_parsed_only_by_the_bounded_child_and_malformed_or_oversized_ones_fail(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	// Arrange
	let world = world(fixture, false).await;
	let pages = &world.pages;
	pages.handle(rest::get("/report.pdf").respond(pdf_response(text_pdf(&[
		&["Page one states the hypothesis."],
		&[],
		&["12345 67890 12345"], // 15 non-whitespace characters
		&["1234567890abcdef"],  // 16 non-whitespace characters
	]))));
	pages.handle(
		rest::get("/malformed.pdf").respond(pdf_response("%PDF-1.7 not really a document")),
	);
	// One byte over the 16 MiB a PDF may take: refused while it streams in,
	// before any child starts.
	pages.handle(rest::get("/oversized.pdf").respond(pdf_response(format!(
		"%PDF-1.7\n{}",
		"0".repeat(aidash_integrations::research::pdf::MAX_PDF_BYTES - 8)
	))));

	// Act
	let [report, malformed, oversized] = read(
		&world,
		[
			json!({"url":world.page("/report.pdf")}),
			json!({"url":world.page("/malformed.pdf")}),
			json!({"url":world.page("/oversized.pdf")}),
		],
	)
	.await;

	// Assert
	assert_eq!(error_code(&malformed), "extraction_failed");
	assert_eq!(error_code(&oversized), "response_too_large");
	if cfg!(target_os = "linux") {
		assert_eq!(report["status"], "ok", "{report}");
		assert_eq!(report["data"]["media_type"], "application/pdf");
		assert_eq!(report["data"]["title"], "実験");
		assert_eq!(report["data"]["page_count"], 4);
		assert_eq!(report["data"]["pages_without_text"], json!([2, 3]));
		assert_eq!(
			report["data"]["text"],
			"Page one states the hypothesis.\n1234567890abcdef\n"
		);
	} else {
		// Without an address-space limit the child refuses every job, so the
		// read fails closed instead of parsing unbounded (ADR 0053).
		assert_eq!(error_code(&report), "extraction_failed");
	}
	world.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn web_request_truncates_multibyte_utf8_preview_at_character_boundary(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world(fixture, true).await;
	*world.model.web_request.lock().unwrap() = true;
	let preview_bytes = aidash_domain::capabilities::files::window_read_bytes(Some(128_000));
	// Make sure preview_bytes splits a 3-byte Japanese character ('あ').
	let lead_ascii = match preview_bytes % 3 {
		0 => "ab",
		1 => "",
		_ => "a",
	};
	let body = format!("{lead_ascii}{}", "あ".repeat(preview_bytes / 3 + 20));
	assert!(body.len() > preview_bytes);
	assert!(!body.is_char_boundary(preview_bytes));
	world
		.pages
		.handle(rest::get("/utf8").respond(MockResponse::text(body.clone())));
	let url = world.page("/utf8");
	*world.model.plan.lock().unwrap() = vec![json!({"method":"GET","url":url})];
	let (status, response) = start(&world, "research", "Request UTF-8 page", &[]).await;
	assert_eq!(status, 200, "{response}");
	let run = only_run(&world).await;
	let finished = step_until(&world, run.id, |run| run.phase().as_str() == "COMPLETED").await;
	let result = finished
		.context
		.events()
		.find_map(|event| match event {
			aidash_domain::context::ContextEvent::Tool { call, result, .. }
				if call.name == "web_request" =>
			{
				Some(common::tool_receipt(result))
			}
			_ => None,
		})
		.expect("Web request in the Run's context");
	assert_eq!(result["http_status"], 200, "{result}");
	assert_eq!(result["body_in_file"], true, "{result}");
	let text = result["text"]
		.as_str()
		.expect("truncated multi-byte UTF-8 preview should remain valid text");
	assert!(!text.is_empty());
	assert!(text.len() < preview_bytes);
	assert!(body.starts_with(text));
	assert_eq!(result["body"]["bytes"], body.len());
	world.close().await;
}
