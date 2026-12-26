//! Deferred capability exposure (`deferred@1`) through the real Harness: a
//! scripted provider discovers, loads and invokes capabilities while every
//! request it receives is recorded for inspection.
use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	domain::{Run, RunControl, RunPhase},
	harness::Harness,
};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use std::collections::BTreeSet;
use std::sync::{
	Mutex,
	atomic::{AtomicUsize, Ordering},
};

const DEFERRED: &str = "2.0.0";
const LEGACY: &str = "2.0.1";
const METADATA_BYTES: usize = 16384;
// Large enough for eager tools and for the largest single bound Tool (#1205),
// but small enough that the discoverable tool schemas together exceed the exposure budget.
const SCHEMA_BYTES: usize = 8192;
const SKILL_BYTES: usize = 2048;
/// Eager outside the schema budget (ADR 0241).
const MEMORY_LOOKUP: [&str; 3] = ["memory_grep", "memory_list", "memory_read"];
const MANDATORY: [&str; 8] = [
	"capability_describe",
	"capability_load",
	"capability_search",
	"capability_unload",
	"human_request",
	"skill_asset_read",
	"task_outcome",
	"thread_read",
];
const EAGER: &str = "plugin_0";
const GUIDE_BODY: &str = "GUIDE-BODY: Draft the release notes from the checklist.";
const ATLAS_BODY: &str = "ATLAS-BODY:";
const DIRECT_BODY: &str = "Load this only when selected";
const LONG_FILE: &str = "αβγδεζηθικλμνξοπρστυφχψω";
const INDEX_HEADER: &str = "Discoverable capabilities that are not loaded";
const CATCH_UP: &str = "Run-message catch-up";

pub(super) enum Reply {
	ContextOverflow,
	Call(&'static str, Value),
	Text(&'static str),
}
type Script = Box<dyn FnMut(&Value, &Value) -> Reply + Send>;
type ConfigEdit<'a> = Box<dyn Fn(&mut Value) + 'a>;

pub(super) struct Deferred {
	pub(super) c: CoreFixture,
	provider: Arc<MockServiceWorker>,
	script: Arc<Mutex<Script>>,
	/// 1-based request numbers the provider rejects with a retryable 503.
	unavailable: Arc<Mutex<BTreeSet<usize>>>,
}

pub(super) const CHAT: &str = "/v1/chat/completions";

pub(super) fn chat_response(count: usize, reply: Reply) -> MockResponse {
	let (finish, message) = match reply {
		Reply::ContextOverflow => {
			return MockResponse::json(
				json!({"error":{"code":"context_length_exceeded","message":"Input is too large"}}),
			)
			.with_status(400);
		}
		Reply::Call(name, arguments) => (
			"tool_calls",
			json!({
				"role":"assistant","content":null,"tool_calls":[{"id":format!("call-{count}"),
				"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]
			}),
		),
		Reply::Text(text) => ("stop", json!({"role":"assistant","content":text})),
	};
	MockResponse::json(json!({
		"choices":[{"index":0,"finish_reason":finish,"message":message}],
		"usage":{"prompt_tokens":1,"completion_tokens":1}
	}))
}

#[rstest::fixture]
fn deferred_script() -> Arc<Mutex<Script>> {
	Arc::new(Mutex::new(Box::new(|_: &Value, _: &Value| {
		Reply::Text("No script.")
	})))
}

#[rstest::fixture]
fn deferred_unavailable() -> Arc<Mutex<BTreeSet<usize>>> {
	Arc::new(Mutex::new(BTreeSet::new()))
}

#[rstest::fixture]
fn deferred_provider(
	#[from(deferred_script)] script: Arc<Mutex<Script>>,
	#[from(deferred_unavailable)] unavailable: Arc<Mutex<BTreeSet<usize>>>,
) -> Shared<BoxFuture<'static, Arc<MockServiceWorker>>> {
	async move {
		let provider = MockServiceWorker::new();
		let count = AtomicUsize::new(0);
		provider.handle(rest::post(CHAT).respond_with(move |request| {
			let count = count.fetch_add(1, Ordering::Relaxed) + 1;
			if unavailable.lock().unwrap().contains(&count) {
				return MockResponse::json(
					json!({"error":{"message":"provider temporarily unavailable"}}),
				)
				.with_status(503);
			}
			let body = request.body_json::<Value>().unwrap();
			let context = crate::common::captured_context(&body);
			let reply = (*script.lock().unwrap())(&body, &context);
			chat_response(count, reply)
		}));
		provider.start().await;
		Arc::new(provider)
	}
	.boxed()
	.shared()
}

pub(super) fn msw_endpoint(
	provider: Shared<BoxFuture<'static, Arc<MockServiceWorker>>>,
) -> EndpointFuture {
	async move { provider.await.url() }.boxed().shared()
}

/// A Core fixture with a scripted provider, before registering test Agent versions.
#[rstest::fixture]
pub(super) async fn scripted_core(
	#[from(deferred_script)] script: Arc<Mutex<Script>>,
	#[from(deferred_unavailable)] unavailable: Arc<Mutex<BTreeSet<usize>>>,
	#[from(deferred_provider)]
	#[with(script.clone(),unavailable.clone())]
	provider: Shared<BoxFuture<'static, Arc<MockServiceWorker>>>,
	#[from(capability_fixture)]
	#[with("aidash://deferred",msw_endpoint(provider.clone()))]
	core: CoreFuture,
) -> Deferred {
	Deferred {
		c: core.await,
		provider: provider.await,
		script,
		unavailable,
	}
}

#[rstest::fixture]
async fn deferred_fixture(#[future] scripted_core: Deferred) -> Deferred {
	let Deferred {
		mut c,
		provider,
		script,
		unavailable,
	} = scripted_core.await;
	let atlas = format!(
		"{ATLAS_BODY} {}",
		"Map every dependency before the release. ".repeat(36)
	);
	for (id, name, description, instructions, files) in [
		(
			"guide-skill",
			"Release guide",
			"Prepare release notes from a checklist",
			GUIDE_BODY.to_owned(),
			json!([{"path":"references/long.md","content":LONG_FILE}]),
		),
		(
			"atlas-skill",
			"Dependency atlas",
			"Map the dependencies of a release",
			atlas,
			json!([]),
		),
	] {
		let entry = json!({"id":id,"version":"1.0.0","kind":"skill","name":{"en":name},"description":{"en":description},"schema":{},"config":{"instructions":instructions,"files":files}});
		register_approved(&c, entry).await;
	}
	for (version, deferred) in [(DEFERRED, true), (LEGACY, false)] {
		register_agent(&c, version, deferred).await;
		c.policy["subjects"][aidash_server::domain::qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(c.f.config.deployment.as_str(), "acme"),
			"research",
			version,
		)] = json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
	}
	crate::common::replace_policy(&c.f.store, "acme", c.policy.clone()).await;
	Deferred {
		c,
		provider,
		script,
		unavailable,
	}
}

/// The revision the Catalog holds for `id`@`version`, or 0 when it holds none.
async fn catalog_revision(c: &CoreFixture, id: &Value, version: &Value) -> i64 {
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, catalog) = request(
		&c.app,
		&c.token,
		"GET",
		&format!("/api/authorization/acme/catalog?node={node}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{catalog}");
	catalog
		.as_array()
		.unwrap()
		.iter()
		.find(|row| {
			row["entry_id"].as_str() == id.as_str()
				&& row["entry_version"].as_str() == version.as_str()
		})
		.map_or(0, |row| row["revision"].as_i64().unwrap())
}

async fn register_approved(c: &CoreFixture, entry: Value) {
	let (status, result) = request(&c.app, &c.token, "POST", "/api/registry", entry.clone()).await;
	assert_eq!(status, 200, "{result}");
	let node = aidash_domain::nodes::NodeName::derived("acme");
	// Registration may already carry an Approval over to this version, so the
	// write must fence the revision the Catalog currently holds (ADR 0029).
	let revision = catalog_revision(c, &entry["id"], &entry["version"]).await;
	let (status, result) = request(
		&c.app,
		&c.token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":node,"entry":{"id":entry["id"],"version":entry["version"]},"expected_revision":revision,"enabled":true}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
}

/// Twin Agents with identical Bindings; only the deferred one has an
/// Exposure policy and an Eager binding.
async fn register_agent(c: &CoreFixture, version: &str, deferred: bool) {
	let node = c.f.config.deployment.as_str();
	let target = |id: &str| json!({"registry_deployment":node,"id":id,"version":"1.0.0"});
	let mut plugin = json!({"kind":"tool","target":target("http"),"alias":EAGER,"narrow":{}});
	if deferred {
		plugin["exposure"] = json!("eager");
	}
	let mut agent = aidash_server::database::test_root(async |outside| {
		c.f.registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				"research",
				"1.1.0",
			)
			.await
	})
	.await
	.unwrap();
	agent.version = version.into();
	agent.binding_normalization = None;
	agent.config["instructions"] = json!("Follow the scripted capability journey.");
	agent.config["bindings"] = json!([
		plugin,
		{"kind":"skill","target":target("guide-skill"),"narrow":{}},
		{"kind":"skill","target":target("atlas-skill"),"narrow":{}},
		{"kind":"source","target":target("fixture-skills"),"narrow":{}},
	]);
	agent.config["remove_default"] = json!([]);
	if deferred {
		agent.config["exposure"] = json!({"version":"deferred@1","metadata_bytes":METADATA_BYTES,"schema_bytes":SCHEMA_BYTES,"skill_bytes":SKILL_BYTES});
	}
	register_approved(c, json!(agent)).await;
}

impl Deferred {
	/// Scripts are set before delegation, while no provider request is in flight.
	pub(super) fn script(&self, script: impl FnMut(&Value, &Value) -> Reply + Send + 'static) {
		*self.script.lock().unwrap() = Box::new(script);
	}
	pub(super) fn requests(&self) -> Vec<Value> {
		self.provider
			.calls_to(CHAT)
			.all()
			.iter()
			.map(|request| request.body_json().unwrap())
			.collect()
	}
	pub(super) async fn delegate(&self, task: Uuid, version: &str) -> Run {
		let (status, result) = request(
			&self.c.app,
			&self.c.token,
			"POST",
			&format!("/api/tasks/{task}/delegate"),
			json!({"node_id":self.c.f.config.deployment,"agent":{"id":"research","version":version}}),
		)
		.await;
		assert_eq!(status, 200, "{result}");
		aidash_server::database::test_root(async |outside| {
			self.c.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == task)
		.unwrap()
	}
	/// One durable step on a fresh Harness: nothing survives in memory between steps.
	pub(super) async fn step(&self) {
		Harness {
			federation: self.c.f.clone(),
		}
		.worker_once()
		.await
		.unwrap();
	}
	pub(super) async fn run(&self, id: Uuid) -> Run {
		aidash_server::database::test_root(async |outside| {
			self.c.f.store.run(outside, &TEST_FIXTURE, id).await
		})
		.await
		.unwrap()
	}
	/// Step until the Run completes, fails, is cancelled or is paused.
	pub(super) async fn drive(&self, id: Uuid) -> Run {
		self.drive_until(id, settled).await
	}

	async fn drive_until(&self, id: Uuid, done: impl Fn(&Run) -> bool) -> Run {
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
		loop {
			self.step().await;
			let run = self.run(id).await;
			if done(&run) {
				return run;
			}
			assert!(
				tokio::time::Instant::now() < deadline,
				"run stalled: phase={} error={:?} state={:?}",
				run.phase(),
				run.causes,
				run.state
			);
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	}
	pub(super) async fn close(self) {
		self.provider.verify();
		self.c.close().await;
	}
}

pub(super) fn settled(run: &Run) -> bool {
	matches!(
		run.phase(),
		RunPhase::Completed | RunPhase::Failed | RunPhase::Cancelled
	) || run.control == RunControl::Paused
}
fn completed(run: &Run) {
	assert_eq!(
		run.phase(),
		RunPhase::Completed,
		"error={:?} state={:?}",
		run.causes,
		run.state
	);
}
fn tool_names(body: &Value) -> BTreeSet<String> {
	let names = body["tools"]
		.as_array()
		.into_iter()
		.flatten()
		.map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
		.collect::<Vec<_>>();
	let unique = names.iter().cloned().collect::<BTreeSet<_>>();
	assert_eq!(unique.len(), names.len(), "duplicate tool: {names:?}");
	unique
}
fn instructions(body: &Value) -> &str {
	body["messages"][0]["content"].as_str().unwrap()
}
fn expected_initial() -> BTreeSet<String> {
	MANDATORY
		.iter()
		.chain(&MEMORY_LOOKUP)
		.chain(&[EAGER])
		.map(|name| (*name).to_owned())
		.collect()
}
/// `(call, result)` of every tool event in a model-visible or durable context.
pub(super) fn events(context: &Value) -> Vec<(&Value, &Value)> {
	context["history"]
		.as_array()
		.into_iter()
		.flatten()
		.map(|entry| entry.get("event").unwrap_or(entry))
		.filter(|event| event["kind"] == "tool")
		.map(|event| (&event["call"], &event["result"]))
		.collect()
}
fn results(context: &Value, name: &str) -> Vec<Value> {
	events(context)
		.into_iter()
		.filter(|(call, _)| call["name"] == name)
		.map(|(_, result)| crate::common::tool_receipt(result))
		.collect()
}
pub(super) fn durable(run: &Run) -> Value {
	serde_json::to_value(&run.context).unwrap()
}
/// Search results of every page so far, in order.
fn found(context: &Value) -> Vec<Value> {
	results(context, "capability_search")
		.into_iter()
		.flat_map(|page| page["results"].as_array().cloned().unwrap_or_default())
		.collect()
}
fn skill_named(context: &Value, name: &str) -> Vec<Value> {
	found(context)
		.into_iter()
		.filter(|result| result["kind"] == "skill" && result["name"] == name)
		.collect()
}
/// Total schema or skill definition bytes subject to exposure budgets,
/// excluding preinstalled Memory Lookup tools (ADR 0241). Every description of
/// the requested `kind` must carry a valid string `alias` and integer `bytes`.
fn described_budget_bytes(
	described: &[Value],
	kind: &str,
	exposed: Option<(&BTreeSet<String>, bool)>,
) -> usize {
	described
		.iter()
		.filter(|detail| detail["kind"] == kind)
		.filter_map(|detail| {
			let alias = detail["alias"]
				.as_str()
				.unwrap_or_else(|| panic!("capability_describe missing alias: {detail}"));
			let bytes = detail["bytes"].as_u64().unwrap_or_else(|| {
				panic!("capability_describe missing bytes for {alias}: {detail}")
			});
			if MEMORY_LOOKUP.contains(&alias) {
				return None;
			}
			if let Some((initial, want)) = exposed
				&& initial.contains(alias) != want
			{
				return None;
			}
			Some(bytes as usize)
		})
		.sum()
}

/// Page through every Discoverable capability, then describe capabilities of
/// each kind until their definitions exceed that kind's budget.
fn discover(context: &Value) -> Option<Reply> {
	let events = events(context);
	let pages = events
		.iter()
		.filter(|(call, _)| {
			call["name"] == "capability_search" && call["arguments"].get("query").is_none()
		})
		.map(|(_, result)| crate::common::tool_receipt(result))
		.collect::<Vec<_>>();
	match pages.last() {
		None => return Some(Reply::Call("capability_search", json!({}))),
		Some(page) if page["next_cursor"].is_string() => {
			return Some(Reply::Call(
				"capability_search",
				json!({"cursor":page["next_cursor"]}),
			));
		}
		_ => {}
	}
	let described = events
		.iter()
		.filter(|(call, _)| call["name"] == "capability_describe")
		.map(|(_, result)| crate::common::tool_receipt(result))
		.collect::<Vec<_>>();
	let full = |kind: &str, budget: usize| described_budget_bytes(&described, kind, None) > budget;
	let (tools_full, skills_full) = (full("tool", SCHEMA_BYTES), full("skill", SKILL_BYTES));
	pages
		.iter()
		.flat_map(|page| page["results"].as_array().into_iter().flatten())
		.filter(|result| match result["kind"].as_str() {
			Some("tool") => !tools_full,
			Some("skill") => !skills_full,
			_ => false,
		})
		.filter_map(|result| result["alias"].as_str())
		.find(|alias| !described.iter().any(|detail| detail["alias"] == *alias))
		.map(|alias| Reply::Call("capability_describe", json!({"alias":alias})))
}
async fn skill_record(c: &CoreFixture) -> String {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	let records: Vec<Value> = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("data"))
			.from(Alias::new("core_records"))
			.and_where(Expr::col(Alias::new("kind")).eq("skills"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(!records.is_empty(), "direct Skills are pinned at admission");
	Value::Array(records).to_string()
}

#[rstest::rstest]
#[tokio::test]
async fn deferred_first_request_exposes_only_mandatory_and_eager_capabilities(
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	d.script(|_, context| discover(context).unwrap_or(Reply::Text("Discovery complete.")));
	let run = d.delegate(d.c.task, DEFERRED).await;
	let finished = d.drive(run.id).await;
	completed(&finished);
	let requests = d.requests();
	let first = &requests[0];
	let initial = expected_initial();
	assert_eq!(tool_names(first), initial);
	let text = instructions(first);
	for body in [GUIDE_BODY, ATLAS_BODY, DIRECT_BODY] {
		assert!(!text.contains(body), "Skill body {body} is not resident");
	}
	assert!(text.contains(INDEX_HEADER), "{text}");
	assert!(
		!text.contains("\"properties\"") && !text.contains("\"parameters\""),
		"no deferred schema in the instructions: {text}"
	);
	let context = durable(&finished);
	let described = results(&context, "capability_describe");
	let discovered = found(&context);
	assert!(
		described.len() < discovered.len(),
		"budgets are exceeded early"
	);
	assert!(
		discovered.len() > 16,
		"search paged through every capability"
	);
	let bytes = |kind: &str, exposed: Option<bool>| {
		described_budget_bytes(&described, kind, exposed.map(|want| (&initial, want)))
	};
	assert!(
		bytes("tool", None) > SCHEMA_BYTES,
		"bound Tools exceed schema_bytes"
	);
	assert!(
		bytes("skill", None) > SKILL_BYTES,
		"bound Skills exceed skill_bytes"
	);
	assert!(bytes("tool", Some(true)) <= SCHEMA_BYTES);
	for detail in &described {
		let alias = detail["alias"].as_str().unwrap();
		assert!(detail["error"].is_null(), "{detail}");
		if detail["kind"] == "tool" && !initial.contains(alias) {
			assert!(
				!text.contains(&detail["detail"]["parameters"].to_string()),
				"deferred schema of {alias} is not in the instructions"
			);
			assert_eq!(detail["budget"], SCHEMA_BYTES);
		}
	}
	// Every Skill is discoverable; same-name direct Skills keep distinct identities.
	let direct = skill_named(&context, "analysis");
	assert_eq!(direct.len(), 2, "{direct:?}");
	assert_ne!(direct[0]["alias"], direct[1]["alias"]);
	assert_eq!(skill_named(&context, "Release guide").len(), 1);
	assert_eq!(skill_named(&context, "Dependency atlas").len(), 1);
	// Discovery never loads anything.
	assert!(finished.context.exposure.is_empty());
	let usage = finished.context.usage.as_ref().unwrap();
	let exposure = usage.exposure.as_ref().unwrap();
	assert!(exposure.schema_bytes <= SCHEMA_BYTES && exposure.skill_bytes == 0);
	assert_eq!(
		exposure
			.exposed
			.iter()
			.map(|(alias, _)| alias.clone())
			.collect::<BTreeSet<_>>(),
		initial
	);
	d.close().await;
}

#[tokio::test]
async fn discover_exempts_memory_lookup_bytes_between_non_exempt_descriptions() {
	let provider = MockServiceWorker::new();
	let count = AtomicUsize::new(0);
	provider.handle(rest::post(CHAT).respond_with(move |request| {
		let count = count.fetch_add(1, Ordering::Relaxed) + 1;
		let body = request.body_json::<Value>().unwrap();
		let context = crate::common::captured_context(&body);
		let reply = discover(&context).unwrap_or(Reply::Text("Discovery complete."));
		chat_response(count, reply)
	}));
	provider.start().await;

	let tool_step = |id: &str, name: &str, arguments: Value, data: Value| -> [Value; 2] {
		let envelope = json!({
			"source": "tool",
			"provenance": {"invocation": id},
			"revision": null,
			"trust": "data",
			"content": {"status": "done", "data": data},
		});
		[
			json!({
				"role": "assistant",
				"content": null,
				"tool_calls": [{
					"id": id,
					"type": "function",
					"function": {"name": name, "arguments": arguments.to_string()},
				}]
			}),
			json!({
				"role": "tool",
				"tool_call_id": id,
				"content": envelope.to_string(),
			}),
		]
	};

	let search = tool_step(
		"call-search",
		"capability_search",
		json!({}),
		json!({
			"results": [
				{"kind": "tool", "alias": "tool_a"},
				{"kind": "tool", "alias": "memory_read"},
				{"kind": "tool", "alias": "tool_b"},
				{"kind": "tool", "alias": "tool_c"},
			]
		}),
	);
	let describe_a = tool_step(
		"call-a",
		"capability_describe",
		json!({"alias": "tool_a"}),
		json!({"kind": "tool", "alias": "tool_a", "bytes": 5000}),
	);
	let describe_exempt = tool_step(
		"call-exempt",
		"capability_describe",
		json!({"alias": "memory_read"}),
		json!({"kind": "tool", "alias": "memory_read", "bytes": 4000}),
	);
	let describe_b = tool_step(
		"call-b",
		"capability_describe",
		json!({"alias": "tool_b"}),
		json!({"kind": "tool", "alias": "tool_b", "bytes": 4000}),
	);

	// 5000 + 4000 exceeds SCHEMA_BYTES (8192) only if the budget-exempt lookup
	// tool is wrongly counted; discovery must continue to `tool_b`.
	let mut messages = Vec::new();
	messages.extend(search);
	messages.extend(describe_a);
	messages.extend(describe_exempt);
	let client = reqwest::Client::new();
	let first: Value = client
		.post(format!("{}{CHAT}", provider.url()))
		.json(&json!({"messages": messages}))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	let call = &first["choices"][0]["message"]["tool_calls"][0];
	assert_eq!(call["function"]["name"], "capability_describe");
	let arguments: Value =
		serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
	assert_eq!(arguments, json!({"alias": "tool_b"}));

	// Once `tool_b` is described, budgeted bytes reach 9000 > 8192, so discovery
	// stops before `tool_c`.
	messages.extend(describe_b);
	let second: Value = client
		.post(format!("{}{CHAT}", provider.url()))
		.json(&json!({"messages": messages}))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert_eq!(second["choices"][0]["finish_reason"], "stop");
	assert_eq!(
		second["choices"][0]["message"]["content"],
		"Discovery complete."
	);
	// Valid mixed exemption control: exposed, exempt, and deferred descriptions
	// split accurately without counting Memory Lookup bytes.
	let initial = BTreeSet::from(["tool_a".to_owned(), "memory_read".to_owned()]);
	let described = vec![
		json!({"kind": "tool", "alias": "tool_a", "bytes": 5000}),
		json!({"kind": "tool", "alias": "memory_read", "bytes": 4000}),
		json!({"kind": "tool", "alias": "tool_b", "bytes": 4000}),
	];
	assert_eq!(described_budget_bytes(&described, "tool", None), 9000);
	assert_eq!(
		described_budget_bytes(&described, "tool", Some((&initial, true))),
		5000
	);
	assert_eq!(
		described_budget_bytes(&described, "tool", Some((&initial, false))),
		4000
	);
	provider.verify();
}

#[test]
#[should_panic(expected = "capability_describe missing alias")]
fn described_budget_bytes_rejects_missing_alias() {
	let context = json!({
		"history": [
			{
				"kind": "tool",
				"call": {"id": "search", "name": "capability_search", "arguments": {}},
				"result": {"status": "done", "data": {"results": []}},
			},
			{
				"kind": "tool",
				"call": {"id": "desc", "name": "capability_describe", "arguments": {}},
				"result": {"status": "done", "data": {"kind": "tool", "bytes": 100}},
			},
		]
	});
	let _: MockResponse = chat_response(1, discover(&context).unwrap_or(Reply::Text("done")));
}

#[test]
#[should_panic(expected = "capability_describe missing bytes")]
fn described_budget_bytes_rejects_missing_bytes() {
	let context = json!({
		"history": [
			{
				"kind": "tool",
				"call": {"id": "search", "name": "capability_search", "arguments": {}},
				"result": {"status": "done", "data": {"results": []}},
			},
			{
				"kind": "tool",
				"call": {"id": "desc", "name": "capability_describe", "arguments": {"alias": "tool_a"}},
				"result": {"status": "done", "data": {"kind": "tool", "alias": "tool_a"}},
			},
		]
	});
	let _: MockResponse = chat_response(1, discover(&context).unwrap_or(Reply::Text("done")));
}

/// Tenants can no longer register memory providers (#1019), so an Agent
/// without a memory Binding gets Built-in Memory (#852) and its builtins.
/// Preinstalled tools need `deferred@1`: a legacy Agent has none (ADR 0241).
#[rstest::rstest]
#[tokio::test]
async fn an_agent_without_a_memory_binding_gets_built_in_memory(
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	d.script(|_, context| {
		let events = events(context);
		match events.len() {
			0 => Reply::Call("capability_describe", json!({"alias":"memory_amend"})),
			1 => Reply::Call(
				"capability_load",
				json!({"alias":"memory_amend","digest":crate::common::tool_receipt(events[0].1)["digest"]}),
			),
			_ => Reply::Text("Done."),
		}
	});
	let run = d.delegate(d.c.task, DEFERRED).await;
	completed(&d.drive(run.id).await);
	let requests = d.requests();
	assert_eq!(requests.len(), 3, "describe, load, then final answer");
	let tools = tool_names(&requests[0]);
	for tool in MEMORY_LOOKUP {
		assert!(tools.contains(tool), "{tool} missing from Built-in Memory");
	}
	// An edit is loaded before its first use, so the first request only lists it.
	assert!(!tools.contains("memory_amend"), "{tools:?}");
	assert!(
		instructions(&requests[0]).contains("memory_amend [tool]"),
		"{}",
		instructions(&requests[0])
	);
	assert!(
		!tool_names(&requests[1]).contains("memory_amend"),
		"describing memory_amend does not expose it before load"
	);
	assert!(
		tool_names(&requests[2]).contains("memory_amend"),
		"explicit capability_load exposes memory_amend"
	);

	// Pre-cutover `legacy@1` Agents receive no Built-in Memory tools (ADR 0241).
	let deferred_requests = requests.len();
	let (status, thread) = request(
		&d.c.app,
		&d.c.token,
		"POST",
		"/api/threads",
		json!({"title":"Legacy memory boundary","request":"Answer directly","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{thread}");
	let legacy_task = serde_json::from_value(thread["task"]["id"].clone()).unwrap();
	d.script(|_, _| Reply::Text("Legacy done."));
	let legacy_run = d.delegate(legacy_task, LEGACY).await;
	completed(&d.drive(legacy_run.id).await);
	let all_requests = d.requests();
	assert!(all_requests.len() > deferred_requests);
	let legacy_tools = tool_names(&all_requests[deferred_requests]);
	for tool in MEMORY_LOOKUP.iter().chain(&["memory_amend"]) {
		assert!(
			!legacy_tools.contains(*tool),
			"legacy@1 Agent must not receive Built-in Memory tool {tool}: {legacy_tools:?}"
		);
	}
	assert!(
		!instructions(&all_requests[deferred_requests]).contains("memory_amend [tool]"),
		"legacy@1 Agent must not list deferred memory_amend"
	);
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deferred_journey_searches_describes_loads_and_invokes_a_tool(
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	d.script(|_, context| {
		let events = events(context);
		match events.len() {
			0 => Reply::Call("capability_search", json!({"query":"file search"})),
			1 => Reply::Call("capability_describe", json!({"alias":"file_search"})),
			2 => Reply::Call(
				"capability_load",
				json!({"alias":"file_search","digest":crate::common::tool_receipt(events[1].1)["digest"]}),
			),
			3 => Reply::Call(
				"file_search",
				json!({"query":"東京","mode":"literal","scope":"references"}),
			),
			_ => Reply::Text("Searched the Reference set."),
		}
	});
	let run = d.delegate(d.c.task, DEFERRED).await;
	let finished = d.drive(run.id).await;
	completed(&finished);
	let requests = d.requests();
	assert_eq!(requests.len(), 5);
	for (index, body) in requests.iter().enumerate() {
		let names = tool_names(body);
		assert!(expected_initial().is_subset(&names));
		assert_eq!(
			names.contains("file_search"),
			index >= 3,
			"request {index} advertises {names:?}"
		);
	}
	let context = durable(&finished);
	let search = found(&context);
	let hit = search
		.iter()
		.find(|result| result["alias"] == "file_search")
		.unwrap();
	assert_eq!(hit["kind"], "tool");
	assert_eq!(hit["loaded"], false);
	let described = &results(&context, "capability_describe")[0];
	assert_eq!(described["digest"], hit["digest"]);
	assert_eq!(described["detail"]["name"], "file_search");
	assert!(described["identity"]["registry"].is_object(), "{described}");
	let loaded = &results(&context, "capability_load")[0];
	assert_eq!(loaded["status"], "loaded", "{loaded}");
	assert_eq!(loaded["identity"], described["identity"]);
	let searched = &results(&context, "file_search")[0];
	assert!(
		searched["error"].is_null() && searched["status"] != "blocked",
		"{searched}"
	);
	assert!(searched["matches"].is_array(), "{searched}");
	let state = serde_json::to_value(&finished.context.exposure).unwrap();
	assert_eq!(state["loaded"].as_array().unwrap().len(), 1, "{state}");
	assert_eq!(state["loaded"][0]["alias"], "file_search");
	assert_eq!(state["loaded"][0]["identity"], described["identity"]);
	assert_eq!(state["loaded"][0]["digest"], described["digest"]);
	let exposure = finished
		.context
		.usage
		.as_ref()
		.unwrap()
		.exposure
		.as_ref()
		.unwrap();
	assert!(
		exposure
			.exposed
			.contains(&("file_search".into(), hit["digest"].as_str().unwrap().into()))
	);
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deferred_invocation_rejections_keep_unloaded_capabilities_unavailable(
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	d.script(|_, context| match events(context).len() {
		0 => Reply::Call("capability_describe", json!({"alias":"no_such_capability"})),
		1 => Reply::Call(
			"capability_load",
			json!({"alias":"no_such_capability","digest":"sha256:0"}),
		),
		2 => Reply::Call(
			"file_read",
			json!({"file_id":Uuid::nil(),"representation":"text"}),
		),
		3 => Reply::Call("skill_load", json!({"skill_id":Uuid::nil()})),
		4 => Reply::Call("capability_unload", json!({"alias":"thread_read"})),
		5 => Reply::Call(
			"capability_load",
			json!({"alias":"file_search","digest":"sha256:stale"}),
		),
		_ => Reply::Text("Every forged call was rejected."),
	});
	let run = d.delegate(d.c.task, DEFERRED).await;
	let finished = d.drive(run.id).await;
	completed(&finished);
	let context = durable(&finished);
	let outcomes = events(&context)
		.into_iter()
		.map(|(call, result)| {
			(
				call["name"].as_str().unwrap(),
				crate::common::tool_receipt(result),
			)
		})
		.collect::<Vec<_>>();
	assert_eq!(outcomes.len(), 6, "{outcomes:?}");
	let error = |index: usize| {
		outcomes[index].1["error"]["code"]
			.as_str()
			.unwrap_or_default()
	};
	assert_eq!(error(0), "capability_unknown", "{outcomes:?}");
	assert_eq!(error(1), "capability_unknown", "{outcomes:?}");
	assert_eq!(
		outcomes[2].1["error"]["code"], "capability_not_loaded",
		"{outcomes:?}"
	);
	assert_eq!(
		outcomes[3].1["error"]["message"], "This Run has no tool named skill_load.",
		"{outcomes:?}"
	);
	assert_eq!(error(4), "capability_mandatory");
	assert_eq!(error(5), "capability_changed", "{outcomes:?}");
	assert!(finished.context.exposure.is_empty());
	for body in d.requests() {
		let names = tool_names(&body);
		assert_eq!(names, expected_initial());
	}
	d.close().await;
}

#[rstest::rstest]
#[case::eager_tool("http")]
#[case::unloaded_skill("guide-skill")]
#[tokio::test]
async fn deferred_revoked_binding_pauses_the_step_like_legacy(
	#[future] deferred_fixture: Deferred,
	#[case] entry: &str,
) {
	let d = Box::pin(deferred_fixture).await;
	d.script(|_, context| {
		if events(context).is_empty() {
			Reply::Call(
				"thread_read",
				json!({"kind":"task","id":context["snapshot"]["task"]["id"]}),
			)
		} else {
			Reply::Text("Read the task.")
		}
	});
	let first = d.delegate(d.c.task, DEFERRED).await;
	// The failed deferred Run keeps its Thread's Working Area (one per Thread
	// and Agent since #1008), so the legacy twin works in a Thread of its own.
	let (status, thread) = request(
		&d.c.app,
		&d.c.token,
		"POST",
		"/api/threads",
		json!({"title":"Legacy research","request":"Use approved tools","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{thread}");
	let second = serde_json::from_value(thread["task"]["id"].clone()).unwrap();
	let mut outcomes = vec![];
	for (revision, (task, version)) in [(d.c.task, DEFERRED), (second, LEGACY)]
		.into_iter()
		.enumerate()
	{
		let run = if version == DEFERRED {
			first.clone()
		} else {
			d.delegate(task, version).await
		};
		let sent = d.requests().len();
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
		// Run-start memory recall may add history before the first inference.
		while d.requests().len() == sent {
			d.step().await;
			assert!(tokio::time::Instant::now() < deadline);
		}
		assert_eq!(d.requests().len(), sent + 1);
		if version == DEFERRED {
			assert!(d.run(run.id).await.context.exposure.is_empty());
			assert!(!instructions(&d.requests()[sent]).contains(GUIDE_BODY));
		}
		// A Catalog withdrawal applies to the whole pinned Binding, even
		// when its Skill body has never been loaded into the model context.
		let (status, result) = request(
			&d.c.app,
			&d.c.token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":entry,"version":"1.0.0"},"expected_revision":1 + 2 * revision,"enabled":false}),
		)
		.await;
		assert_eq!(status, 200, "{result}");
		let failed = d.drive(run.id).await;
		assert_eq!(
			d.requests().len(),
			sent + 1,
			"no inference after revocation"
		);
		outcomes.push((
			failed.phase().to_string(),
			failed.control,
			failed.causes.wait_detail().map(str::to_owned),
		));
		let (status, result) = request(
			&d.c.app,
			&d.c.token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":entry,"version":"1.0.0"},"expected_revision":2 + 2 * revision,"enabled":true}),
		)
		.await;
		assert_eq!(status, 200, "{result}");
	}
	assert_eq!(outcomes[0].1, RunControl::Paused, "{outcomes:?}");
	assert!(outcomes[0].2.is_some(), "{outcomes:?}");
	assert_eq!(
		outcomes[0], outcomes[1],
		"deferred revocation matches legacy"
	);
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deferred_discovery_never_reveals_foreign_unbound_or_unapproved_entries(
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	let node = d.c.f.config.deployment.clone();
	let zebra = |id: &str| json!({"id":id,"version":"1.0.0","kind":"tool","name":{"en":"Zebra ledger"},"description":{"en":"Zebra ledger secret tool"},"capabilities":[],"languages":["en"],"schema":{"type":"object"},"config":{"registry_deployment":node,"provider":"integration.http@1","operation":"invoke","default_alias":id.replace('-', "_"),"tier":"integration","transport":{"transport":"http","endpoint":"https://tools.example.com/effect","replay":"idempotent"}}});
	// Approved for this tenant but never bound.
	register_approved(&d.c, zebra("zebra-unbound")).await;
	// Registered on this Node but approved nowhere.
	let (status, result) = request(
		&d.c.app,
		&d.c.token,
		"POST",
		"/api/registry",
		zebra("zebra-unapproved"),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	let foreign = json!({"tenant":"globex","subjects":{"carol":{"kind":"user"}},"policies":[{"id":"globex-work","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]});
	crate::common::tenant_root(&d.c.f, "globex").await;
	let (status, result) = request(
		&d.c.app,
		&common::administrator_token(&d.c.f.store.pool).await,
		"POST",
		"/api/authorization/globex",
		json!({"expected_revision":0,"bundle":foreign}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	test_root(async |outside| {
		d.c.f
			.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("globex").unwrap(),
				serde_json::from_value(zebra("zebra-foreign")).unwrap(),
			)
			.await
	})
	.await
	.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: d.c.f.store.pool.clone(),
		}
		.set_catalog(
			outside,
			"globex",
			&aidash_domain::nodes::NodeName::derived("globex"),
			&aidash_server::registry::EntityRef {
				id: "zebra-foreign".into(),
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
	const FORGED: [&str; 5] = [
		"zebra_unbound",
		"zebra_unapproved",
		"zebra_foreign",
		"shell",
		"code_interpreter",
	];
	d.script(|_, context| {
		let events = events(context);
		// Inspect every search page before testing forged aliases. The separate
		// first-request case covers positive descriptions and their budgets.
		let page = events
			.iter()
			.rev()
			.find(|(call, _)| {
				call["name"] == "capability_search" && call["arguments"].get("query").is_none()
			})
			.map(|(_, result)| *result);
		match page {
			None => return Reply::Call("capability_search", json!({})),
			Some(page) if page["next_cursor"].is_string() => {
				return Reply::Call("capability_search", json!({"cursor":page["next_cursor"]}));
			}
			_ => {}
		}
		if !events
			.iter()
			.any(|(call, _)| call["arguments"]["query"] == "zebra ledger")
		{
			return Reply::Call("capability_search", json!({"query":"zebra ledger"}));
		}
		let tried = events
			.iter()
			.filter_map(|(call, _)| call["arguments"]["alias"].as_str())
			.collect::<BTreeSet<_>>();
		match FORGED.iter().find(|alias| !tried.contains(**alias)) {
			Some(alias) => Reply::Call("capability_describe", json!({"alias":alias})),
			None => Reply::Text("Discovery is isolated."),
		}
	});
	let run = d.delegate(d.c.task, DEFERRED).await;
	let finished = d.drive(run.id).await;
	completed(&finished);
	let context = durable(&finished);
	let leaked = |value: &Value| {
		let text = value.to_string().to_lowercase();
		text.contains("zebra")
			|| ["shell", "code_interpreter", "outbound_get", "file_share"]
				.iter()
				.any(|alias| text.contains(&format!("\"alias\":\"{alias}\"")))
	};
	for (call, result) in events(&context) {
		match call["name"].as_str().unwrap() {
			"capability_search" => assert!(!leaked(result), "{result}"),
			"capability_describe"
				if FORGED.contains(&call["arguments"]["alias"].as_str().unwrap()) =>
			{
				assert_eq!(result["error"]["code"], "capability_unknown", "{result}");
			}
			"capability_describe" => assert!(!leaked(result), "{result}"),
			name => panic!("unexpected call {name}"),
		}
	}
	let zebra_page = events(&context)
		.into_iter()
		.find(|(call, _)| call["arguments"]["query"] == "zebra ledger")
		.map(|(_, result)| crate::common::tool_receipt(result))
		.unwrap();
	assert_eq!(zebra_page["results"], json!([]), "{zebra_page}");
	for body in d.requests() {
		let text = instructions(&body);
		assert!(text.contains(INDEX_HEADER));
		assert!(
			!text.contains("more — use capability_search"),
			"the whole index is visible"
		);
		assert!(!text.to_lowercase().contains("zebra"), "{text}");
		for alias in ["shell", "code_interpreter", "outbound_get", "file_share"] {
			assert!(!text.contains(&format!("\n{alias} [tool]")), "{text}");
		}
		assert!(tool_names(&body).iter().all(|name| !name.contains("zebra")));
	}
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deferred_skills_load_once_and_read_assets_in_chunks(#[future] deferred_fixture: Deferred) {
	let d = Box::pin(deferred_fixture).await;
	d.script(|_, context| {
		let events = events(context);
		let guide = skill_named(context, "Release guide");
		let direct = skill_named(context, "analysis");
		let load = |skill: &Value| {
			Reply::Call(
				"capability_load",
				json!({"alias":skill["alias"],"digest":skill["digest"]}),
			)
		};
		let read = |skill: &Value, extra: Value| {
			let mut input = json!({"alias":skill["alias"],"digest":skill["digest"]});
			input
				.as_object_mut()
				.unwrap()
				.extend(extra.as_object().unwrap().clone());
			Reply::Call("skill_asset_read", input)
		};
		match events.len() {
			0 => Reply::Call("capability_search", json!({"query":"release guide"})),
			1 | 2 => load(&guide[0]),
			3 => Reply::Call("capability_search", json!({"query":"analysis"})),
			4 | 5 => load(&direct[0]),
			6 => read(
				&guide[0],
				json!({"path":"references/long.md","max_chars":5}),
			),
			7 => read(
				&guide[0],
				json!({"path":"references/long.md","offset":crate::common::tool_receipt(events[6].1)["next_offset"]}),
			),
			8 => read(
				&direct[0],
				json!({"path":"references/guide.md","max_chars":1}),
			),
			9 => read(&direct[0], json!({"path":"../scripts/analyze.py"})),
			_ => Reply::Text("Read the Skill assets."),
		}
	});
	let run = d.delegate(d.c.task, DEFERRED).await;
	let finished = d.drive(run.id).await;
	completed(&finished);
	let context = durable(&finished);
	let guide = &skill_named(&context, "Release guide")[0];
	let direct = skill_named(&context, "analysis");
	assert_eq!(direct.len(), 2);
	assert_ne!(
		direct[0]["alias"], direct[1]["alias"],
		"same-name Skills keep distinct identities"
	);
	let loads = results(&context, "capability_load");
	assert_eq!(
		loads
			.iter()
			.map(|result| result["status"].as_str().unwrap_or_default())
			.collect::<Vec<_>>(),
		["loaded", "already_loaded", "loaded", "already_loaded"],
		"{loads:?}"
	);
	for repeated in [&loads[1], &loads[3]] {
		assert!(repeated.get("exposure_update").is_none());
	}
	assert!(
		loads
			.iter()
			.all(|result| !result.to_string().contains(GUIDE_BODY)
				&& !result.to_string().contains(DIRECT_BODY)),
		"bodies are resident, never returned"
	);
	let reads = results(&context, "skill_asset_read");
	assert_eq!(reads[0]["content"], "αβγδε", "{}", reads[0]);
	assert_eq!(reads[0]["next_offset"], 5);
	assert_eq!(reads[0]["truncated"], true);
	assert_eq!(
		reads[1]["content"],
		&LONG_FILE[LONG_FILE.char_indices().nth(5).unwrap().0..]
	);
	assert_eq!(reads[1]["offset"], 5);
	assert!(reads[1]["next_offset"].is_null());
	assert_eq!(reads[1]["truncated"], false);
	assert_eq!(reads[2]["content"], "東", "{}", reads[2]);
	assert_eq!(reads[2]["next_offset"], 1);
	assert_eq!(reads[2]["truncated"], true);
	assert!(reads[3]["error"].is_string(), "path escape: {}", reads[3]);
	let block = |alias: &Value| format!("\nSkill {} (", alias.as_str().unwrap());
	for (index, body) in d.requests().iter().enumerate() {
		let text = instructions(body);
		// Request n follows n tool results: the guide is loaded by result 2 and
		// the direct Skill by result 5.
		let (guide_resident, direct_resident) = (index >= 2, index >= 5);
		assert_eq!(
			text.matches(GUIDE_BODY).count(),
			usize::from(guide_resident)
		);
		assert_eq!(
			text.matches(&block(&guide["alias"])).count(),
			usize::from(guide_resident)
		);
		assert_eq!(
			text.matches(DIRECT_BODY).count(),
			usize::from(direct_resident)
		);
		assert_eq!(
			text.matches(&block(&direct[0]["alias"])).count(),
			usize::from(direct_resident)
		);
		assert!(!text.contains(ATLAS_BODY));
		assert_eq!(
			text.contains(&format!("\n{} [skill]", guide["alias"].as_str().unwrap())),
			!guide_resident,
			"a resident Skill leaves the index"
		);
	}
	let state = serde_json::to_value(&finished.context.exposure).unwrap();
	let loaded = state["loaded"].as_array().unwrap();
	assert_eq!(loaded.len(), 2, "{state}");
	assert_eq!(loaded[0]["alias"], guide["alias"]);
	assert!(loaded[0]["identity"]["registry"].is_object(), "{state}");
	assert_eq!(loaded[1]["alias"], direct[0]["alias"]);
	assert!(loaded[1]["identity"]["direct_skill"].is_object(), "{state}");
	assert!(
		!skill_record(&d.c).await.contains("\"loaded\":true"),
		"deferred@1 never writes the Skill record's loaded flag"
	);
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deferred_exposure_survives_fresh_harness_instances_without_duplication(
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	d.script(|_, context| {
		let events = events(context);
		let tool = found(context)
			.into_iter()
			.find(|result| result["alias"] == "file_search");
		let guide = skill_named(context, "Release guide");
		match events.len() {
			0 => Reply::Call("capability_search", json!({"query":"file search"})),
			1 => Reply::Call(
				"capability_load",
				json!({"alias":"file_search","digest":tool.unwrap()["digest"]}),
			),
			2 => Reply::Call("capability_search", json!({"query":"release guide"})),
			3 => Reply::Call(
				"capability_load",
				json!({"alias":guide[0]["alias"],"digest":guide[0]["digest"]}),
			),
			4 => Reply::Call(
				"file_search",
				json!({"query":"release","mode":"literal","scope":"references"}),
			),
			_ => Reply::Text("Finished after restarts."),
		}
	});
	let run = d.delegate(d.c.task, DEFERRED).await;
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
	let mut seen: Vec<Value> = vec![];
	let finished = loop {
		// Each step runs on a new Harness and reloads the Run from Postgres.
		d.step().await;
		let current = d.run(run.id).await;
		let loaded = serde_json::to_value(&current.context.exposure).unwrap()["loaded"]
			.as_array()
			.cloned()
			.unwrap_or_default();
		assert!(
			loaded.starts_with(&seen),
			"persisted identities never change: {seen:?} -> {loaded:?}"
		);
		seen = loaded;
		if settled(&current) {
			break current;
		}
		assert!(tokio::time::Instant::now() < deadline);
	};
	completed(&finished);
	assert_eq!(
		seen.iter()
			.map(|loaded| loaded["kind"].as_str().unwrap())
			.collect::<Vec<_>>(),
		["tool", "skill"]
	);
	let requests = d.requests();
	assert_eq!(requests.len(), 6);
	for (index, body) in requests.iter().enumerate() {
		let text = instructions(body);
		assert_eq!(text.matches("# Agent instructions").count(), 1);
		assert_eq!(text.matches(INDEX_HEADER).count(), 1);
		assert_eq!(
			text.matches("Follow the scripted capability journey.")
				.count(),
			1
		);
		assert_eq!(text.matches(GUIDE_BODY).count(), usize::from(index >= 4));
		assert_eq!(tool_names(body).contains("file_search"), index >= 2);
	}
	let searched = results(&durable(&finished), "file_search")[0].clone();
	assert!(searched["error"].is_null(), "{searched}");
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deferred_run_message_catch_up_advertises_only_thread_read(
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	let current_thread = aidash_server::database::test_root(async |outside| {
		d.c.f.store.task(outside, &TEST_FIXTURE, d.c.task).await
	})
	.await
	.unwrap()
	.thread_id;
	// Exercise an explicit current Thread on the first chunk and the
	// provider's blank optional selector on every continuation (#1539).
	d.script(move |_, context| {
		if !context["snapshot"]["turn_instructions"]
			.to_string()
			.contains(CATCH_UP)
		{
			return Reply::Text("Done.");
		}
		let current = &context["snapshot"];
		let required = current["run_messages"]
			.as_array()
			.into_iter()
			.flatten()
			.filter(|entry| entry["requires_thread_read"] == true)
			.map(|entry| entry["record"]["id"].clone())
			.chain(
				current["deferred_run_message_reads"]
					.as_array()
					.into_iter()
					.flatten()
					.cloned(),
			)
			.collect::<Vec<_>>();
		let events = events(context);
		for id in required {
			let last = events
				.iter()
				.rev()
				.find(|(call, _)| call["name"] == "thread_read" && call["arguments"]["id"] == id);
			match last {
				None => {
					return Reply::Call(
						"thread_read",
						json!({"kind":"message","id":id,"thread_id":current_thread,"max_chars":40}),
					);
				}
				Some((_, result)) if result["next_offset"].is_u64() => {
					return Reply::Call(
						"thread_read",
						json!({"kind":"message","id":id,"thread_id":"","offset":result["next_offset"]}),
					);
				}
				Some(_) => {}
			}
		}
		Reply::Text("The user sent two corrections about the release.")
	});
	let run = d.delegate(d.c.task, DEFERRED).await;
	let limit = test_root(async |outside| d.c.f.run_message_limit(outside, &run).await)
		.await
		.unwrap();
	for content in [
		"Please include the rollback steps.",
		"担当者も教えてください。Also name the release owner.",
	] {
		let key = format!("human:{}:{}", run.id, Uuid::new_v4());
		test_root(async |outside| {
			d.c.f
				.admit_run_message(outside, &run, "human", content, &key, limit)
				.await
		})
		.await
		.unwrap();
		test_root(async |outside| d.c.f.deliver_run_messages(outside, &run).await)
			.await
			.unwrap();
	}
	// An earlier summary turns every later run message into catch-up.
	let summarized =
		test_root(async |outside| d.c.f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()[0]
			.seq;
	let worker = Uuid::new_v4();
	let mut leased = d.c.f.store.lease_run(worker, 30).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	leased.context.run_message_summary = "The user wants a release checklist.".into();
	leased.context.run_message_summary_seq = summarized;
	leased.observed_input_seq = summarized;
	d.c.f
		.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::MessageReceived,
		)
		.await
		.unwrap();
	d.c.f
		.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	let finished = d.drive(run.id).await;
	completed(&finished);
	let requests = d.requests();
	let (catch_up, ordinary): (Vec<_>, Vec<_>) = requests.iter().partition(|body| {
		common::captured_context(body)["snapshot"]["turn_instructions"]
			.to_string()
			.contains(CATCH_UP)
	});
	assert!(!catch_up.is_empty() && !ordinary.is_empty(), "{requests:?}");
	let context = common::captured_context(catch_up.last().unwrap());
	let reads = results(&context, "thread_read");
	assert!(
		reads.len() >= 2,
		"the provider needs both parts of the record"
	);
	let mut record = String::new();
	for page in reads {
		assert_eq!(page["offset"], record.chars().count());
		record.push_str(page["content"].as_str().unwrap());
		if !page["next_offset"].is_null() {
			assert_eq!(page["next_offset"], record.chars().count());
		}
	}
	let message: Value = serde_json::from_str(&record).unwrap();
	assert_eq!(
		message["content"],
		"担当者も教えてください。Also name the release owner."
	);
	for body in &catch_up {
		assert_eq!(tool_names(body), BTreeSet::from(["thread_read".to_owned()]));
	}
	// The resumed step can also read the Native journal recorded during catch-up.
	let mut expected = expected_initial();
	expected.extend(["journal_read", "journal_search"].map(str::to_owned));
	for body in &ordinary {
		let names = tool_names(body);
		assert!(names.contains("human_request") && names.contains("thread_read"));
		assert_eq!(names, expected);
	}
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn legacy_registry_skill_binding_does_not_require_mounted_skills(
	#[future] scripted_core: Deferred,
) {
	let d = scripted_core.await;
	register_approved(
		&d.c,
		json!({
			"id": "guide-skill",
			"version": "1.0.0",
			"kind": "skill",
			"name": {"en": "Release guide"},
			"description": {"en": "Prepare release notes from a checklist"},
			"schema": {},
			"config": {"instructions": GUIDE_BODY}
		}),
	)
	.await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut agent = aidash_server::database::test_root(async |outside| {
		d.c.f
			.registry
			.get(outside, &tenant, "research", "1.1.0")
			.await
	})
	.await
	.unwrap();
	agent.version = LEGACY.into();
	agent.binding_normalization = None;
	agent.config["remove_default"] = json!(aidash_domain::registry::bindings::builtin_skills::IDS);
	agent.config["bindings"] = json!([{
		"kind": "skill",
		"target": {
			"registry_deployment": d.c.f.config.deployment,
			"id": "guide-skill",
			"version": "1.0.0"
		},
		"narrow": {}
	}]);
	register_approved(&d.c, json!(agent)).await;
	let mut policy = d.c.policy.clone();
	let node = aidash_domain::nodes::NodeAddress::derived(d.c.f.config.deployment.as_str(), "acme");
	policy["subjects"][aidash_server::domain::qualified_agent(&node, "research", LEGACY)] =
		json!({"kind":"agent","node":aidash_domain::nodes::NodeName::derived("acme")});
	common::replace_policy(&d.c.f.store, "acme", policy).await;
	d.script(|_, context| {
		if results(context, "skill_list").is_empty() {
			Reply::Call("skill_list", json!({}))
		} else {
			Reply::Text("Read the release guide.")
		}
	});
	let run = d.delegate(d.c.task, LEGACY).await;
	let finished = d.drive(run.id).await;
	let requests = d.requests();
	d.close().await;

	completed(&finished);
	assert!(instructions(&requests[0]).contains(GUIDE_BODY));
	let context = durable(&finished);
	let list = results(&context, "skill_list");
	assert_eq!(list.len(), 1, "{context}");
	assert_eq!(list[0]["status"], "completed", "{}", list[0]);
	assert_eq!(list[0]["skills"], json!([]));
	assert_eq!(list[0]["next_cursor"], Value::Null);
	assert_eq!(list[0]["truncated"], false);
}

#[rstest::rstest]
#[tokio::test]
async fn legacy_agent_beside_deferred_keeps_legacy_tools_and_skill_record(
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	d.script(|_, context| {
		let list = results(context, "skill_list");
		match events(context).len() {
			0 => Reply::Call("skill_list", json!({})),
			1 => Reply::Call(
				"skill_load",
				json!({"skill_id":list[0]["skills"][0]["skill_id"]}),
			),
			_ => Reply::Text("Loaded the legacy Skill."),
		}
	});
	let run = d.delegate(d.c.task, LEGACY).await;
	let finished = d.drive(run.id).await;
	completed(&finished);
	let requests = d.requests();
	assert_eq!(requests.len(), 3);
	for body in &requests {
		let names = tool_names(body);
		for name in [
			"skill_list",
			"skill_load",
			"skill_read",
			"thread_read",
			"human_request",
			"file_search",
			"file_read",
			EAGER,
		] {
			assert!(names.contains(name), "missing {name}: {names:?}");
		}
		assert!(
			names
				.iter()
				.all(|name| !name.starts_with("capability_") && name != "skill_asset_read"),
			"{names:?}"
		);
		let text = instructions(body);
		assert!(text.contains("Skill guide-skill@1.0.0:") && text.contains(GUIDE_BODY));
		assert!(text.contains(ATLAS_BODY));
		assert!(text.contains("Pinned Skills"));
		assert!(!text.contains(INDEX_HEADER));
	}
	let context = durable(&finished);
	let loaded = &results(&context, "skill_load")[0];
	assert!(
		loaded["content"]
			.as_str()
			.is_some_and(|content| content.contains(DIRECT_BODY)),
		"{loaded}"
	);
	assert!(
		context.get("exposure").is_none(),
		"legacy Runs have no Exposure set"
	);
	assert!(finished.context.usage.as_ref().unwrap().exposure.is_none());
	assert!(
		skill_record(&d.c).await.contains("\"loaded\":true"),
		"legacy skill_load still writes the Skill record"
	);
	d.close().await;
}

/// #1844: two OCR Readers sent a mangled 71-character digest three times and
/// paused. A legacy Run now never sees a Skill digest, loads by skill_id
/// alone, and the same Run recovers from that Repeat Pause by resuming.
#[rstest::rstest]
#[tokio::test]
async fn legacy_skill_load_selects_by_skill_id_and_resumes_after_a_repeat_pause(
	#[future] deferred_fixture: Deferred,
) {
	const READER: &str = "sha256:3650088552cd4d781f41cdd481a1c147a4be8caf";
	let d = Box::pin(deferred_fixture).await;
	d.script(|_, context| {
		let list = results(context, "skill_list");
		let skill_id = || list[0]["skills"][0]["skill_id"].clone();
		match events(context).len() {
			0 => Reply::Call("skill_list", json!({})),
			1..=3 => Reply::Call(
				"skill_load",
				json!({"skill_id":skill_id(),"expected_digest":READER}),
			),
			4 => Reply::Call("skill_load", json!({"skill_id":skill_id()})),
			_ => Reply::Text("Loaded the Skill."),
		}
	});
	let run = d.delegate(d.c.task, LEGACY).await;
	let paused = d.drive(run.id).await;
	assert_eq!(paused.control, RunControl::Paused, "{paused:?}");
	assert!(
		paused
			.causes
			.wait_detail()
			.is_some_and(|error| error.starts_with("Repeat Pause: skill_load")),
		"{:?}",
		paused.causes
	);
	let context = durable(&paused);
	let listed = &results(&context, "skill_list")[0]["skills"];
	assert!(
		listed
			.as_array()
			.unwrap()
			.iter()
			.all(|skill| skill.get("digest").is_none()),
		"{listed}"
	);
	let refused = results(&context, "skill_load");
	assert_eq!(refused.len(), 3, "{context}");
	for result in &refused {
		assert_eq!(result["error"]["code"], "skill_digest_invalid", "{result}");
	}
	assert!(refused[1]["notice"].is_string(), "{}", refused[1]);

	let (status, resumed) = request(
		&d.c.app,
		&d.c.token,
		"POST",
		&format!("/api/executions/{}/control", run.id),
		json!({"action":"resume"}),
	)
	.await;
	assert_eq!(status, 200, "{resumed}");
	let finished = d.drive(run.id).await;
	completed(&finished);
	let context = durable(&finished);
	let loads = results(&context, "skill_load");
	assert_eq!(loads.len(), 4, "{context}");
	let loaded = &loads[3];
	assert!(
		loaded["content"]
			.as_str()
			.is_some_and(|content| content.contains(DIRECT_BODY)),
		"{loaded}"
	);
	assert!(loaded["skill"].get("digest").is_none(), "{loaded}");
	let requests = d.requests();
	// list, three refused loads, the load after resuming, the answer: one Run.
	assert_eq!(requests.len(), 6);
	for body in &requests {
		let text = instructions(body);
		let pinned = text
			.split_once("Pinned Skills (select by UUID and origin; use skill_load):\n")
			.map(|(_, list)| list)
			.unwrap_or_default();
		assert!(!pinned.contains("\"digest\""), "{pinned}");
	}
	// No request, its instructions and tool results included, carries a pinned digest.
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let source = aidash_server::database::test_root(async |outside| {
		d.c.f
			.registry
			.get(outside, &tenant, "fixture-skills", "1.0.0")
			.await
	})
	.await
	.unwrap();
	let digests: Vec<&str> = source.config["source"]["attachments"]
		.as_array()
		.unwrap()
		.iter()
		.map(|item| item["digest"].as_str().unwrap())
		.collect();
	assert!(!digests.is_empty());
	for body in &requests {
		let text = body.to_string();
		assert!(
			digests.iter().all(|digest| !text.contains(digest)),
			"a model request shows a Skill digest"
		);
	}
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deferred_skill_source_reenters_thinking_after_a_retryable_provider_error(
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	// The first boundary and the boundary after the direct Skill load are each
	// retried once; the retry reuses the boundary's Source observation.
	d.unavailable.lock().unwrap().extend([1, 4]);
	d.script(|_, context| {
		let direct = skill_named(context, "analysis");
		match events(context).len() {
			0 => Reply::Call("capability_search", json!({"query":"analysis"})),
			1 => Reply::Call(
				"capability_load",
				json!({"alias":direct[0]["alias"],"digest":direct[0]["digest"]}),
			),
			_ => Reply::Text("Loaded after retries."),
		}
	});
	let run = d.delegate(d.c.task, DEFERRED).await;
	let finished = d.drive(run.id).await;
	completed(&finished);
	let requests = d.requests();
	assert_eq!(requests.len(), 5, "two rejected requests were retried");
	for (failed, retried) in [(0, 1), (3, 4)] {
		assert_eq!(
			instructions(&requests[failed]),
			instructions(&requests[retried]),
			"a retry re-enters the same boundary"
		);
		assert_eq!(
			tool_names(&requests[failed]),
			tool_names(&requests[retried])
		);
	}
	assert!(!instructions(&requests[1]).contains(DIRECT_BODY));
	assert_eq!(instructions(&requests[4]).matches(DIRECT_BODY).count(), 1);
	let loaded = results(&durable(&finished), "capability_load")[0].clone();
	assert_eq!(loaded["status"], "loaded", "{loaded}");
	assert_eq!(finished.context.exposure.loaded.len(), 1);
	d.close().await;
}

/// The mandatory request cannot be resent unchanged. A successful retry
/// clears the episode. Repeated rejection pauses the Run with a context reason.
#[rstest::rstest]
#[tokio::test]
async fn provider_context_overflow_pauses_on_the_minimum_request(
	#[future] scripted_core: Deferred,
) {
	let d = Box::pin(scripted_core).await;
	d.script(|_, _| Reply::ContextOverflow);
	let run = d.delegate(d.c.task, "1.1.0").await;
	let end = d.drive(run.id).await;
	assert_eq!(end.control, RunControl::Paused);
	assert_eq!(end.context.recovery.rejected.len(), 1);
	assert_eq!(
		end.recovery.context_reason,
		Some(aidash_domain::context::recovery::Failure::ContextUnreducible)
	);
	d.step().await;
	assert_eq!(d.requests().len(), 1);
	d.close().await;
}

/// The first verdict sends the working model back with the judge's reason.
/// Only the second answer is published, with the Task outcome the judge chose.
#[rstest::rstest]
#[case::met("met", RunPhase::Completed)]
#[case::impossible("impossible", RunPhase::Failed)]
#[tokio::test]
async fn goal_feedback_precedes_the_single_judged_completion(
	#[case] verdict: &'static str,
	#[case] phase: RunPhase,
	#[future] scripted_core: Deferred,
) {
	let d = Box::pin(scripted_core).await;
	let task = aidash_server::database::test_root(async |outside| {
		d.c.f.store.task(outside, &TEST_FIXTURE, d.c.task).await
	})
	.await
	.unwrap();
	let path = format!("/api/tasks/{}/goal", task.id);
	let goal = "Explain whether the chart is ready.";
	let (status, body) = request(
		&d.c.app,
		&d.c.token,
		"PATCH",
		&path,
		json!({"expected_revision":task.revision,"goal":goal}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let mut judgments = 0;
	d.script(move |request, _| {
		if request["tools"]
			.as_array()
			.is_some_and(|tools| !tools.is_empty())
		{
			if judgments == 0 {
				return Reply::Text("First draft.");
			}
			assert!(request.to_string().contains("Check the missing chart"));
			return Reply::Text("Reviewed the chart status.");
		}
		judgments += 1;
		let data = request.to_string();
		assert!(data.contains(goal));
		if judgments == 1 {
			assert!(data.contains("First draft."));
			Reply::Text(r#"{"verdict":"not_yet","reason":"Check the missing chart"}"#)
		} else {
			assert!(data.contains("Reviewed the chart status."));
			match verdict {
				"met" => Reply::Text(r#"{"verdict":"met","reason":"Chart verified"}"#),
				_ => Reply::Text(r#"{"verdict":"impossible","reason":"Chart unavailable"}"#),
			}
		}
	});
	let run = d.delegate(task.id, "1.1.0").await;
	let end = d.drive(run.id).await;
	assert_eq!(end.phase(), phase, "{end:?}");
	let (status, detail) = request(&d.c.app, &d.c.token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{detail}");
	let judgments = detail["verdicts"].as_array().unwrap();
	assert_eq!(judgments.len(), 2, "{detail}");
	assert_eq!(judgments[0]["judgment"]["verdict"], "not_yet");
	assert_eq!(judgments[1]["judgment"]["verdict"], verdict);
	let snapshot = aidash_server::database::test_root(async |outside| {
		d.c.f
			.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await
	})
	.await
	.unwrap();
	let messages: Vec<_> = snapshot
		.messages
		.iter()
		.filter_map(|message| {
			let details = message.completion.as_ref()?;
			(details.task_id == task.id).then_some((message.content.as_str(), &details.verdict))
		})
		.collect();
	assert_eq!(messages.len(), 1);
	assert_eq!(messages[0].0, "Reviewed the chart status.");
	assert_eq!(json!(messages[0].1), judgments[1]["judgment"]);
	d.close().await;
}

/// A spent Budget fences the provider dispatch before it spends an attempt.
#[rstest::rstest]
#[case::stop("stop")]
#[case::sleep("sleep")]
#[tokio::test]
async fn a_hard_budget_limit_fences_the_next_model_request(
	#[future] scripted_core: Deferred,
	#[case] policy: &str,
) {
	use aidash_domain::run_state::{RunState, WaitingState};

	let d = Box::pin(scripted_core).await;
	let run = d.delegate(d.c.task, "1.1.0").await;
	let db = d.c.f.store.pool.fixture_driver();
	let budget = Uuid::now_v7();
	sqlx::query("INSERT INTO budgets (id, tenant, scope_kind, scope_key, period, hard_limit_nanocredits, on_hard_limit, recipients, revision, created_at, created_by, updated_at) VALUES ($1, 'acme', 'tenant', '', 'monthly', 10, $2, '{}', 1, now(), 'alice', now())")
		.bind(budget)
		.bind(policy)
		.execute(db)
		.await
		.unwrap();
	sqlx::query("INSERT INTO budget_spend (tenant, day, node, root_subject, duty_id, spent_nanocredits, unpriced_calls) VALUES ('acme', date_trunc('day', now(), 'UTC'), $1, 'alice', $2, 10, 0)")
		.bind(run.node.as_str())
		.bind(Uuid::nil())
		.execute(db)
		.await
		.unwrap();

	// A slow first pass may only move the Run to Thinking. Check the
	// dispatch fence on every pass, including that intermediate state.
	let stopped = d
		.drive_until(run.id, |current| {
			assert!(
				d.requests().is_empty(),
				"a spent Budget reached the provider"
			);
			settled(current)
				|| matches!(&current.state, RunState::Waiting(wait)
				if matches!(wait.as_ref(), WaitingState::Outage { .. }))
		})
		.await;
	assert!(
		stopped
			.causes
			.wait_detail()
			.is_some_and(|message| message.contains(&budget.to_string())),
		"{stopped:?}"
	);
	if policy == "stop" {
		assert_eq!(stopped.control, RunControl::Paused);
		let events = test_root(async |outside| {
			d.c.f
				.store
				.events(outside, &TEST_FIXTURE, 0, Some(run.thread_id), 100)
				.await
		})
		.await
		.unwrap();
		assert!(
			events
				.iter()
				.any(|event| event.kind == "execution.budget_exhausted")
		);
	} else {
		assert_eq!(stopped.control, run.control);
		assert!(matches!(&stopped.state, RunState::Waiting(wait)
			if matches!(wait.as_ref(), WaitingState::Outage { service, .. } if service == "Budget")));
	}
	assert_eq!(stopped.step, run.step);
	assert!(stopped.recovery.retry.is_none());
	assert!(d.requests().is_empty());
	let dispatched: i64 =
		sqlx::query_scalar("SELECT count(*) FROM inference_usage WHERE run_id = $1")
			.bind(run.id)
			.fetch_one(db)
			.await
			.unwrap();
	assert_eq!(dispatched, 0);
	d.close().await;
}

/// Two individually valid Sources may not mount the same Skill identity into
/// one Run. The registry refuses the aggregate when the Agent version is
/// published, so no Run can be admitted with it and no model is called.
#[rstest::rstest]
#[tokio::test]
async fn repeated_skill_identity_across_sources_is_refused_at_registration(
	#[future] scripted_core: Deferred,
) {
	// Arrange: a second Source carrying the same Skills as `fixture-skills`.
	let d = Box::pin(scripted_core).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut duplicate = aidash_server::database::test_root(async |outside| {
		d.c.f
			.registry
			.get(outside, &tenant, "fixture-skills", "1.0.0")
			.await
	})
	.await
	.unwrap();
	duplicate.id = "duplicate-fixture-skills".into();
	register_approved(&d.c, json!(duplicate)).await;
	let mut agent = aidash_server::database::test_root(async |outside| {
		d.c.f
			.registry
			.get(outside, &tenant, "research", "1.1.0")
			.await
	})
	.await
	.unwrap();
	let version = "2.1.0";
	agent.version = version.into();
	agent.binding_normalization = None;
	// Version 1.1.0 already binds `fixture-skills`.
	agent.config["bindings"]
		.as_array_mut()
		.unwrap()
		.push(json!({
			"kind":"source","target":{"registry_deployment":d.c.f.config.deployment,
				"id":"duplicate-fixture-skills","version":"1.0.0"}
		}));

	// Act
	let (status, response) =
		request(&d.c.app, &d.c.token, "POST", "/api/registry", json!(agent)).await;

	// Assert: refused with the aggregate reason; nothing was published, so a
	// delegation to that version is refused too and reaches no model.
	assert_eq!(status, 400, "{response}");
	assert!(
		response
			.to_string()
			.contains("ambiguous or excessive aggregate Skill Sources"),
		"{response}"
	);
	assert!(
		aidash_server::database::test_root(async |outside| d
			.c
			.f
			.registry
			.get(outside, &tenant, "research", version)
			.await)
		.await
		.is_err()
	);
	let (status, response) = request(
		&d.c.app,
		&d.c.token,
		"POST",
		&format!("/api/tasks/{}/delegate", d.c.task),
		json!({"node_id":d.c.f.config.deployment,"agent":{"id":"research","version":version}}),
	)
	.await;
	assert_ne!(status, 200, "{response}");
	assert!(
		aidash_server::database::test_root(async |outside| d
			.c
			.f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	assert!(d.requests().is_empty());
	d.close().await;
}

/// The registry refuses an Agent version whose Bindings
/// break a definition rule, before anything is stored: each case names the
/// reason the caller sees. One fixture serves the table, because every
/// refusal leaves the registry unchanged.
#[rstest::rstest]
#[tokio::test]
async fn agent_definitions_breaking_binding_rules_are_refused(#[future] scripted_core: Deferred) {
	let d = Box::pin(scripted_core).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let base = aidash_server::database::test_root(async |outside| {
		d.c.f
			.registry
			.get(outside, &tenant, "research", "1.1.0")
			.await
	})
	.await
	.unwrap();
	let node = d.c.f.config.deployment.clone();
	let target = |id: &str| json!({"registry_deployment":node,"id":id,"version":"1.0.0"});
	let tool = |narrow: Value| json!({"kind":"tool","target":target("http"),"alias":"fetch","narrow":narrow});
	// Any sandboxed bundle the fixture approved for the Node.
	let bundle = aidash_server::database::test_root(async |outside| {
		d.c.f
			.registry
			.list(
				outside,
				&tenant,
				&aidash_server::registry::Search {
					kind: Some("bundle".into()),
					..Default::default()
				},
			)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|bundle| bundle.tags.iter().any(|tag| tag == "sandboxed"))
	.map(|bundle| json!({"registry_deployment":node,"id":bundle.id,"version":bundle.version}))
	.unwrap();
	let cases: Vec<(&str, ConfigEdit<'_>, &str)> = vec![
		(
			"exposure without the deferred policy",
			Box::new(|config: &mut Value| {
				let mut binding = tool(json!({}));
				binding["exposure"] = json!("eager");
				config["bindings"] = json!([binding]);
			}),
			"Binding exposure requires the deferred@1 policy",
		),
		(
			"the same target twice",
			Box::new(|config: &mut Value| {
				config["bindings"] = json!([tool(json!({})), {"kind":"tool","target":target("http"),"alias":"fetch_again","narrow":{}}]);
			}),
			"duplicate Binding target",
		),
		(
			"an alias on a Source",
			Box::new(|config: &mut Value| {
				config["bindings"] = json!([{"kind":"source","target":target("fixture-skills"),"alias":"named","narrow":{}}]);
			}),
			"Only Tool Bindings accept an alias. Only Bundle Bindings accept members, with at most 128 unique names",
		),
		(
			"members on a Tool",
			Box::new(|config: &mut Value| {
				let mut binding = tool(json!({}));
				binding["members"] = json!(["one"]);
				config["bindings"] = json!([binding]);
			}),
			"Only Tool Bindings accept an alias. Only Bundle Bindings accept members, with at most 128 unique names",
		),
		(
			"an alias with a space",
			Box::new(|config: &mut Value| {
				let mut binding = tool(json!({}));
				binding["alias"] = json!("two words");
				config["bindings"] = json!([binding]);
			}),
			"alias",
		),
		(
			"decision restrictions on a Tool",
			Box::new(|config: &mut Value| {
				config["bindings"] = json!([tool(
					json!({"decision":{"threshold":"3fd3333333333333","preserve_recent":6,"forbid_apply":false,"max_calls_per_run":null}})
				)]);
			}),
			"decision restrictions require a Decider Binding",
		),
		(
			"concurrency on a Source",
			Box::new(|config: &mut Value| {
				config["bindings"] = json!([{"kind":"source","target":target("fixture-skills"),"narrow":{"concurrency":"sequential"}}]);
			}),
			"concurrency restrictions require a Tool or Bundle Binding",
		),
		(
			"no permitted host",
			Box::new(|config: &mut Value| {
				config["bindings"] = json!([tool(json!({"allowed_hosts":[]}))]);
			}),
			"capability restrictions have an empty intersection",
		),
		(
			"a zero limit",
			Box::new(|config: &mut Value| {
				config["bindings"] = json!([tool(json!({"limits":{"max_bytes":0}}))]);
			}),
			"capability restrictions have an empty intersection",
		),
		(
			"a host restriction on a Tool without URLs",
			Box::new(|config: &mut Value| {
				config["bindings"] = json!([tool(json!({"allowed_hosts":["example.com"]}))]);
			}),
			"provider does not support the submitted restriction",
		),
		(
			"a Tool Binding to a Source",
			Box::new(|config: &mut Value| {
				config["bindings"] =
					json!([{"kind":"tool","target":target("fixture-skills"),"narrow":{}}]);
			}),
			"Tool Binding requires a Tool descriptor",
		),
		(
			"a bundle Binding to a Tool",
			Box::new(|config: &mut Value| {
				config["bindings"] = json!([{"kind":"bundle","target":target("http"),"narrow":{}}]);
			}),
			"invalid or recursive bundle expansion",
		),
		(
			"a bundle member the bundle does not declare",
			Box::new(|config: &mut Value| {
				config["bindings"] = json!([{"kind":"bundle","target":bundle.clone(),"members":["no_such_operation"],"narrow":{}}]);
			}),
			"bundle member selection names an undeclared operation",
		),
		(
			"an alias of a reserved operation",
			Box::new(|config: &mut Value| {
				let mut binding = tool(json!({}));
				binding["alias"] = json!("shell");
				config["bindings"] = json!([binding]);
			}),
			"tool alias impersonates a reserved operation",
		),
		(
			"a model reference to a Tool",
			Box::new(|config: &mut Value| {
				config["model"] = json!({"id":"http","version":"1.0.0"});
			}),
			"http must reference a model",
		),
		(
			"a Decider on another Node",
			Box::new(|config: &mut Value| {
				config["bindings"] = json!([{"kind":"decider","target":{"registry_deployment":"aidash://elsewhere","id":"decider","version":"1.0.0"},"narrow":{}}]);
			}),
			"Decider requires an execution-node Binding",
		),
	];
	for (index, (case, mutate, reason)) in cases.into_iter().enumerate() {
		let mut agent = base.clone();
		agent.version = format!("9.0.{index}");
		agent.binding_normalization = None;
		mutate(&mut agent.config);
		let (status, response) =
			request(&d.c.app, &d.c.token, "POST", "/api/registry", json!(agent)).await;
		assert_eq!(status, 400, "{case}: {response}");
		assert!(
			response.to_string().contains(reason),
			"{case}: expected {reason:?} in {response}"
		);
		assert!(
			aidash_server::database::test_root(async |outside| d
				.c
				.f
				.registry
				.get(outside, &tenant, "research", &agent.version)
				.await)
			.await
			.is_err(),
			"{case}: a refused version was stored"
		);
	}
	// The same definition without the breaking field is accepted.
	let mut agent = base.clone();
	agent.version = "9.1.0".into();
	agent.binding_normalization = None;
	let (status, response) =
		request(&d.c.app, &d.c.token, "POST", "/api/registry", json!(agent)).await;
	assert_eq!(status, 200, "{response}");
	assert!(d.requests().is_empty());
	d.close().await;
}

/// A Run executes only the Binding closure its admission pinned. A retained
/// snapshot that no longer matches what was admitted fails the Run closed with
/// the reason, before any model request.
#[rstest::rstest]
#[case::schema("{binding_snapshot,schema_version}", json!(99), "invalid or oversized Run Binding snapshot")]
#[case::agent("{binding_snapshot,agent,version}", json!("9.9.9"), "snapshot lacks its Agent definition")]
#[case::digest("{binding_snapshot,bindings,0,digest}", json!("0000"), "Run Binding definition identity or digest changed")]
#[tokio::test]
async fn a_run_whose_pinned_bindings_changed_fails_before_any_model_request(
	#[case] path: &str,
	#[case] value: Value,
	#[case] reason: &str,
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	let run = d.delegate(d.c.task, LEGACY).await;
	assert!(run.context.binding_snapshot.is_some());
	let mut tx =
		d.c.f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
	let changed = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("context"),
					reinhardt::query::SimpleExpr::CustomWithExpr(
						"jsonb_set(context, ?::text[], ?::jsonb)".into(),
						vec![
							reinhardt::query::Expr::value(path).into(),
							reinhardt::query::Expr::value(value.clone()).into(),
						],
					),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run.id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(changed, 1);

	let failed = d.drive(run.id).await;

	assert_eq!(failed.phase(), RunPhase::Failed, "{failed:?}");
	let error = failed.causes.end_detail().unwrap_or_default();
	assert!(error.contains(reason), "{error}");
	assert!(d.requests().is_empty(), "no model request was sent");
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn explicit_skill_source_delivers_attributed_data_until_approval_is_withdrawn(
	#[future] deferred_fixture: Deferred,
) {
	let d = Box::pin(deferred_fixture).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let registry = &d.c.f.registry;
	let mut source = aidash_server::database::test_root(async |outside| {
		registry
			.get(outside, &tenant, "fixture-skills", "1.0.0")
			.await
	})
	.await
	.unwrap();
	source.version = "1.1.0".into();
	source.config["context_source"] = json!({
		"provider":"aidash.native-context/1","operation":"skills","tools":{"read":[],"write":[],"detail":null},
		"pin":{"policy":"always"},"volatility":"run"
	});
	let ids: BTreeSet<String> = source.config["source"]["attachments"]
		.as_array()
		.unwrap()
		.iter()
		.map(|item| item["skill_id"].as_str().unwrap().to_owned())
		.collect();
	register_approved(&d.c, json!(source)).await;

	let mut agent = aidash_server::database::test_root(async |outside| {
		registry.get(outside, &tenant, "research", LEGACY).await
	})
	.await
	.unwrap();
	agent.version = "2.1.0".into();
	agent.binding_normalization = None;
	let binding = agent.config["bindings"]
		.as_array_mut()
		.unwrap()
		.iter_mut()
		.find(|binding| binding["target"]["id"] == "fixture-skills")
		.unwrap();
	binding["target"]["version"] = json!(source.version);
	register_approved(&d.c, json!(agent)).await;
	let mut policy = d.c.policy.clone();
	let node = aidash_domain::nodes::NodeAddress::derived(d.c.f.config.deployment.as_str(), "acme");
	policy["subjects"][aidash_server::domain::qualified_agent(&node, "research", &agent.version)] =
		json!({"kind":"agent","node":node.node});
	common::replace_policy(&d.c.f.store, "acme", policy).await;
	d.script(|_, context| {
		if events(context).is_empty() {
			Reply::Call("skill_list", json!({}))
		} else {
			Reply::Text("Read the available Skills.")
		}
	});

	let run = d.delegate(d.c.task, &agent.version).await;
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
	while d.requests().is_empty() {
		d.step().await;
		assert!(tokio::time::Instant::now() < deadline, "no first inference");
	}
	let requests = d.requests();
	assert_eq!(requests.len(), 1);
	let first = &requests[0];
	let context = common::captured_context(first);
	let sources = context["snapshot"]["context_sources"].as_array().unwrap();
	let mut seen = BTreeSet::new();
	for item in sources
		.iter()
		.filter(|item| item["provenance"]["identity"]["source"]["id"] == source.id)
	{
		assert_eq!(
			item["provenance"]["identity"]["source"]["version"],
			source.version
		);
		assert_eq!(item["trust"], "data");
		let metadata: Value = serde_json::from_str(item["content"].as_str().unwrap()).unwrap();
		let id = metadata["skill_id"].as_str().unwrap();
		assert!(seen.insert(id.to_owned()), "duplicate Skill {id}");
		assert!(!instructions(first).contains(id));
	}
	assert_eq!(seen, ids);
	assert!(instructions(first).contains(GUIDE_BODY));

	let revision = catalog_revision(&d.c, &json!(source.id), &json!(source.version)).await;
	let (status, revoked) = common::post(&d.c.app, &d.c.token, "/api/authorization/acme/catalog",
		json!({"node":node.node,"entry":{"id":source.id,"version":source.version},"expected_revision":revision,"enabled":false})).await;
	assert_eq!(status, 200, "{revoked}");
	let ended = d.drive(run.id).await;
	assert_ne!(ended.phase(), RunPhase::Completed);
	assert_eq!(
		d.requests().len(),
		1,
		"no inference with withdrawn Skill data"
	);
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn legacy_skill_read_supports_skill_id_and_digest_for_release_skills(
	#[future] scripted_core: Deferred,
) {
	let d = scripted_core.await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut agent = aidash_server::database::test_root(async |outside| {
		d.c.f
			.registry
			.get(outside, &tenant, "research", "1.1.0")
			.await
	})
	.await
	.unwrap();
	agent.version = LEGACY.into();
	agent.binding_normalization = None;
	agent.config["remove_default"] = json!([]);
	register_approved(&d.c, json!(agent)).await;
	let mut policy = d.c.policy.clone();
	let node = aidash_domain::nodes::NodeAddress::derived(d.c.f.config.deployment.as_str(), "acme");
	policy["subjects"][aidash_server::domain::qualified_agent(&node, "research", LEGACY)] =
		json!({"kind":"agent","node":node.node});
	common::replace_policy(&d.c.f.store, "acme", policy).await;
	use aidash_domain::capabilities::skills::SkillLoadOutcome;
	let run = d.delegate(d.c.task, LEGACY).await;
	let expected = run
		.context
		.binding_snapshot
		.as_ref()
		.unwrap()
		.bindings
		.iter()
		.find(|binding| binding.identity.id == "aidash.skill-creator")
		.unwrap()
		.digest
		.clone();
	d.script(move |_, context| {
		let list = results(context, "skill_list");
		let skill = list.first().and_then(|value| {
			value["skills"]
				.as_array()?
				.iter()
				.find(|item| item["name"] == "Skill authoring")
		});
		match events(context).len() {
			0 => Reply::Call("skill_list", json!({})),
			1 => {
				let skill = skill.expect("release skill in skill_list");
				Reply::Call(
					"skill_load",
					json!({"skill_id": skill["skill_id"], "expected_digest": expected}),
				)
			}
			2 => {
				let skill = skill.expect("release skill in skill_list");
				Reply::Call(
					"skill_read",
					json!({
						"skill_id": skill["skill_id"],
						"digest": expected,
						"path": "scripts/quick_validate.py",
						"offset": 0,
						"max_chars": 250
					}),
				)
			}
			_ => Reply::Text("Read release skill asset."),
		}
	});
	let finished = d.drive(run.id).await;
	completed(&finished);
	let context = durable(&finished);
	for tool in ["skill_list", "skill_load", "skill_read"] {
		let output = &results(&context, tool)[0];
		assert!(!output.to_string().contains(r#""digest":"#), "{tool}");
	}
	let load: SkillLoadOutcome =
		serde_json::from_value(results(&context, "skill_load")[0].clone()).unwrap();
	assert!(matches!(load, SkillLoadOutcome::Release(receipt) if receipt.loaded));
	let read = results(&context, "skill_read")[0].clone();
	assert_eq!(read["status"], "completed", "{read}");
	assert_eq!(read["path"], "scripts/quick_validate.py", "{read}");
	assert!(
		read["text"].as_str().is_some_and(|text| !text.is_empty()),
		"{read}"
	);
	assert_eq!(read["content"], read["text"], "{read}");
	assert_eq!(read["truncated"], true, "{read}");
	assert!(read["next_offset"].as_u64().is_some(), "{read}");
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn conducted_participant_refuses_unbound_or_unapproved_skills(
	#[future] deferred_fixture: Deferred,
) {
	use aidash_server::authorization::{
		Authorization, identity::Actor, services::execution::testing::start_conducted_handoff,
	};

	let d = Box::pin(deferred_fixture).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	// Register an agent WITHOUT any Skill bindings (remove default skills).
	let mut plain = aidash_server::database::test_root(async |outside| {
		d.c.f
			.registry
			.get(outside, &tenant, "research", DEFERRED)
			.await
	})
	.await
	.unwrap();
	plain.id = "plain-participant".into();
	plain.version = "1.0.0".into();
	// The fetched definition carries server-owned normalization; a new
	// registration may not send it back (the Registry rejects it as read-only).
	plain.binding_normalization = None;
	// A team member's own tools do not fit the small budget of this fixture.
	plain.config["exposure"] = json!({"version":"deferred@1"});
	plain.config["remove_default"] = json!(aidash_domain::registry::bindings::builtin_skills::IDS);
	plain.config["bindings"] = json!([]);
	register_approved(&d.c, json!(plain)).await;
	let mut policy = d.c.policy.clone();
	let node = aidash_domain::nodes::NodeAddress::derived(d.c.f.config.deployment.as_str(), "acme");
	policy["subjects"]
		[aidash_server::domain::qualified_agent(&node, "plain-participant", "1.0.0")] =
		json!({"kind":"agent","node":node.node});
	common::replace_policy(&d.c.f.store, "acme", policy).await;

	let topology = common::fixture_topology(
		&d.c.f,
		&aidash_domain::registry::EntityRef {
			id: "plain-participant".into(),
			version: "1.0.0".into(),
		},
	)
	.await;
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: d.c.f.store.pool.clone(),
		})
		.authenticate(outside, &d.c.token)
		.await
	})
	.await
	.unwrap() else {
		panic!("fixture subject credential");
	};
	let handoff = start_conducted_handoff(
		&d.c.f,
		&identity,
		"Unbound skill test",
		"Verify unbound skills cannot be used.",
		"Try to call capability_load on an unbound skill.",
		&topology,
		Some(aidash_domain::TaskModel {
			model: aidash_domain::registry::EntityRef {
				id: "model".into(),
				version: "1.0.0".into(),
			},
			reasoning_effort: None,
		}),
		None,
	)
	.await
	.unwrap();

	d.script(|_, context| match events(context).len() {
		0 => Reply::Call("capability_search", json!({"query":"skill creator"})),
		1 => Reply::Call(
			"capability_load",
			json!({"alias":"aidash.skill-creator@1.0.0","digest":"bogus"}),
		),
		_ => Reply::Text("Refused as expected."),
	});
	let finished = d.drive(handoff.agent_run.id).await;
	let context = durable(&finished);
	assert_eq!(results(&context, "capability_search").len(), 1);
	assert!(found(&context).iter().all(|entry| entry["kind"] != "skill"));
	let loaded = results(&context, "capability_load");
	assert_eq!(loaded.len(), 1);
	assert!(
		loaded[0]["status"] == "rejected",
		"unbound capability_load must be refused: {loaded:?}"
	);
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn conducted_deferred_participant_uses_capability_search_load_and_skill_asset_read(
	#[future] deferred_fixture: Deferred,
) {
	use aidash_server::authorization::{
		Authorization, identity::Actor, services::execution::testing::start_conducted_handoff,
	};

	let d = Box::pin(deferred_fixture).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut participant = aidash_server::database::test_root(async |outside| {
		d.c.f
			.registry
			.get(outside, &tenant, "research", DEFERRED)
			.await
	})
	.await
	.unwrap();
	participant.id = "deferred-skill-participant".into();
	participant.version = "1.0.0".into();
	// The fetched definition carries server-owned normalization; a new
	// registration may not send it back (the Registry rejects it as read-only).
	participant.binding_normalization = None;
	// A team member's own tools do not fit the small budget of this fixture.
	participant.config["exposure"] = json!({"version":"deferred@1"});
	participant.config["remove_default"] = json!([]);
	register_approved(&d.c, json!(participant)).await;
	let mut policy = d.c.policy.clone();
	let node = aidash_domain::nodes::NodeAddress::derived(d.c.f.config.deployment.as_str(), "acme");
	policy["subjects"]
		[aidash_server::domain::qualified_agent(&node, "deferred-skill-participant", "1.0.0")] =
		json!({"kind":"agent","node":node.node});
	common::replace_policy(&d.c.f.store, "acme", policy).await;

	let topology = common::fixture_topology(
		&d.c.f,
		&aidash_domain::registry::EntityRef {
			id: "deferred-skill-participant".into(),
			version: "1.0.0".into(),
		},
	)
	.await;
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: d.c.f.store.pool.clone(),
		})
		.authenticate(outside, &d.c.token)
		.await
	})
	.await
	.unwrap() else {
		panic!("fixture subject credential");
	};
	let handoff = start_conducted_handoff(
		&d.c.f,
		&identity,
		"Deferred conducted participant",
		"Verify deferred capability_search, capability_load and skill_asset_read.",
		"Search, load, and read quick_validate.py.",
		&topology,
		Some(aidash_domain::TaskModel {
			model: aidash_domain::registry::EntityRef {
				id: "model".into(),
				version: "1.0.0".into(),
			},
			reasoning_effort: None,
		}),
		None,
	)
	.await
	.unwrap();

	d.script(|_, context| {
		let searches = results(context, "capability_search");
		let authoring = searches
			.first()
			.and_then(|value| value["results"].as_array())
			.and_then(|items| {
				items
					.iter()
					.find(|item| item["name"] == "Skill authoring")
					.cloned()
			});
		match events(context).len() {
			0 => Reply::Call("capability_search", json!({"query":"Skill authoring"})),
			1 => {
				let cap = authoring.unwrap_or_else(|| {
					panic!("Skill authoring in capability_search: {searches:?}")
				});
				Reply::Call(
					"capability_load",
					json!({"alias": cap["alias"], "digest": cap["digest"]}),
				)
			}
			2 => {
				// The loaded capability keeps the alias the search reported.
				let cap = authoring.clone().unwrap_or_else(|| {
					panic!("Skill authoring in capability_search: {searches:?}")
				});
				Reply::Call(
					"skill_asset_read",
					json!({
						"alias": cap["alias"],
						"digest": cap["digest"],
						"path": "scripts/quick_validate.py",
						"offset": 0,
						"max_chars": 200
					}),
				)
			}
			_ => Reply::Text("Completed deferred skill asset read."),
		}
	});
	let finished = d.drive(handoff.agent_run.id).await;
	completed(&finished);
	let context = durable(&finished);
	let asset = results(&context, "skill_asset_read")[0].clone();
	assert!(
		asset["content"]
			.as_str()
			.is_some_and(|text| text.contains("def validate_skill") || !text.is_empty()),
		"{asset}"
	);
	d.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn skill_http_endpoints_keep_pinned_digests_private(#[future] deferred_fixture: Deferred) {
	let d = Box::pin(deferred_fixture).await;
	let run = d.delegate(d.c.task, LEGACY).await;
	let mut id = Value::Null;
	for operation in ["list", "load", "read"] {
		let input = match operation {
			"list" => json!({}),
			"load" => json!({"skill_id":id}),
			_ => json!({"skill_id":id,"path":"SKILL.md"}),
		};
		let (status, output) = request(
			&d.c.app,
			&d.c.token,
			"POST",
			&format!("/api/executions/{}/skills/{operation}", run.id),
			input,
		)
		.await;
		assert_eq!(status, 200, "{operation}: {output}");
		assert!(!output.to_string().contains(r#""digest":"#), "{operation}");
		if operation == "list" {
			id = output["skills"][0]["skill_id"].clone();
			assert!(id.is_string());
		} else {
			assert_eq!(output["skill"]["skill_id"], id);
			assert!(output["content"].as_str().unwrap().contains(DIRECT_BODY));
		}
	}
	d.close().await;
}
