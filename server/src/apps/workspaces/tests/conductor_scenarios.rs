//! Real worker, local scripted provider, and authenticated Card APIs.
// rstest 0.26.1 drops function-level allows from tests with cases.
#![allow(clippy::too_many_arguments)]
use crate::common::tool_receipt as receipt;
use crate::common::{self, upstream_fixtures};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::{Run, RunPhase, nodes::NodeAddress};
use aidash_server::apps::workspaces::services::duties::pass;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::scope::begin_fixture_deployment;
use aidash_server::database::test_root;
use aidash_server::{federation::Federation, harness::Harness};
use chrono::{Duration as Span, Utc};
use common::native_application as fixture;
use reinhardt::query::ExprTrait as _;
use reinhardt::{
	Injectable,
	test::{fixtures::server::TestServerGuard, stub::StubRouter},
};
use serde_json::{Value, json};
use std::{
	collections::{BTreeMap, BTreeSet, VecDeque},
	sync::{Arc, Mutex},
};
use uuid::Uuid;

// #1439: E2E coverage of conducted work, one file per topic. Each is a child
// module so it reuses this harness (`super::Scenario`, `super::call`, ...).
#[path = "conductor_e2e/conductor_requests.rs"]
mod conductor_requests;
#[path = "conductor_e2e/duty_handoff.rs"]
mod duty_handoff;
#[path = "conductor_e2e/external_agent_seats.rs"]
mod external_agent_seats;
#[path = "conductor_e2e/playbook_authoring.rs"]
mod playbook_authoring;
#[path = "conductor_e2e/playbooks.rs"]
mod playbooks;
#[path = "conductor_e2e/run_inputs.rs"]
mod run_inputs;
#[path = "conductor_e2e/scaling.rs"]
mod scaling;
#[path = "conductor_e2e/stop_recovery.rs"]
mod stop_recovery;
#[path = "conductor_e2e/topology.rs"]
mod topology;
#[path = "conductor_e2e/unconfirmed_plan_reads.rs"]
mod unconfirmed_plan_reads;
#[path = "conductor_e2e/work_queue_external_recovery.rs"]
mod work_queue_external_recovery;
#[path = "conductor_e2e/work_queue_items.rs"]
mod work_queue_items;

enum Start {
	Design,
	Configurator,
	Requester(Value),
	Conductor(Value),
	/// A Playbook chosen at start with `playbook_use: adapted`.
	Adapted(Value),
	/// A registered Playbook document used as written (`true`) or adapted.
	Playbook(Value, bool),
}

struct Scenario {
	runtime: Federation,
	app: common::TestApplication,
	token: String,
	thread: Uuid,
	run: Uuid,
	/// The named Scratch Space the request was started in, if any.
	space: Option<Uuid>,
	responses: Arc<Mutex<VecDeque<Value>>>,
	requests: Arc<Mutex<Vec<Value>>>,
	/// Answers a provider request before the script does; see `respond_with`.
	responder: Responder,
	_provider: TestServerGuard,
}

/// Chooses a reply from the request body, or `None` to fall back to the script.
/// Concurrent Work Queue items reach the provider in no fixed order, so a test
/// that runs several at once matches on the request instead of a FIFO script.
type BeforeReply = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;
type ChosenReply = (Option<Value>, Option<BeforeReply>);
type Responder = Arc<Mutex<Option<Box<dyn FnMut(&Value) -> ChosenReply + Send>>>>;

/// A scripted provider failure instead of a message: answered with `status`
/// and, when given, a Retry-After header in seconds.
fn http_failure(status: u16, retry_after: Option<u64>) -> Value {
	json!({"__http_status": status, "__retry_after": retry_after})
}

fn provider_reply(message: Value) -> reinhardt::Response {
	if let Some(status) = message["__http_status"].as_u64() {
		let status = http::StatusCode::from_u16(status as u16).unwrap();
		let mut response = reinhardt::Response::new(status)
			.with_json(&json!({"error":{"message":"scripted provider failure"}}))
			.unwrap();
		if let Some(seconds) = message["__retry_after"].as_u64() {
			response = response.with_header("Retry-After", &seconds.to_string());
		}
		return response;
	}
	let finish = if message["tool_calls"].is_array() {
		"tool_calls"
	} else {
		"stop"
	};
	reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":finish,"message":message}],"usage":{"prompt_tokens":12,"completion_tokens":5}})).unwrap()
}

fn say(text: &str) -> Value {
	json!({"role":"assistant","content":text})
}

fn message_text_content(content: &Value) -> String {
	if let Some(s) = content.as_str() {
		return s.to_owned();
	}
	content
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(|part| part["text"].as_str())
		.collect::<Vec<_>>()
		.join("\n")
}

/// A judge can have investigation tools and can quote other model requests.
fn goal_judge_request(request: &Value) -> bool {
	message_text_content(&request["messages"][0]["content"])
		.contains("You judge whether a task's Goal has been met")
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

/// Unwrap all `user`-role message text leaves from a provider request body.
/// Native projection wraps team notices in JSON `Envelope` strings, so JSON
/// string leaves must be decoded before scanning line prefixes.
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

/// The unique delivery_refs that the `user` notices name, in arrival order.
fn extract_delivery_refs(body: &Value) -> Vec<Uuid> {
	let mut seen = BTreeSet::new();
	user_text_leaves(body)
		.iter()
		.flat_map(|leaf| conductor_requests::delivery_refs(leaf))
		.filter(|id| seen.insert(*id))
		.collect()
}

/// Return unwrapped tool results in chronological order for `tool_name`.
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
			let result = raw.get("content").cloned().unwrap_or(raw);
			out.push(receipt(&result));
		}
	}
	out
}

// During Run input pagination the model only gets thread_read. This
// summary turn must not consume a Conductor or a Participant reply.
fn run_message_catch_up(request: &Value) -> bool {
	request["tools"]
		.as_array()
		.is_some_and(|tools| tools.len() == 1 && tools[0]["function"]["name"] == "thread_read")
		&& request["messages"]
			.to_string()
			.contains("Run-message catch-up:")
}

/// Answers a catch-up turn: first each message the harness requires to be
/// read, then `summary`.
fn catch_up_reply(request: &Value, summary: &str) -> Option<Value> {
	if !run_message_catch_up(request) {
		return None;
	}
	Some(required_read(request).unwrap_or_else(|| say(summary)))
}

/// Reads the next message the harness requires before it accepts any other
/// reply, in any turn. Large notices arrive as references; a reply that skips
/// them is refused and the Run thinks again forever.
fn required_read(request: &Value) -> Option<Value> {
	next_read(request, |entry| {
		(entry["requires_thread_read"] == true).then_some(&entry["record"]["id"])
	})
}

/// Reads the next message given as a reference, also one that is data: the
/// harness wraps that one and leaves the read to the Agent.
fn referenced_read(request: &Value) -> Option<Value> {
	next_read(request, |entry| {
		[entry, &entry["content"]]
			.into_iter()
			.find(|entry| entry["content"].is_null() && entry["record"]["id"].is_string())
			.map(|entry| &entry["record"]["id"])
	})
}

fn next_read(request: &Value, wanted: impl Fn(&Value) -> Option<&Value>) -> Option<Value> {
	let offers_read = request["tools"].as_array().is_some_and(|tools| {
		tools
			.iter()
			.any(|tool| tool["function"]["name"] == "thread_read")
	});
	if !offers_read {
		return None;
	}
	let context = common::captured_context(request);
	let snapshot = &context["snapshot"];
	let required = snapshot["run_messages"]
		.as_array()
		.into_iter()
		.flatten()
		.filter_map(wanted)
		.chain(
			snapshot["deferred_run_message_reads"]
				.as_array()
				.into_iter()
				.flatten(),
		);
	let history = context["history"].as_array().unwrap();
	required
		.filter(|id| {
			!history.iter().any(|event| {
				event["call"]["name"] == "thread_read" && &event["call"]["arguments"]["id"] == *id
			})
		})
		.map(|id| call("thread_read", json!({"kind":"message","id":id})))
		.next()
}

fn execution_summary_reply(body: &Value, prose: &str) -> Option<Value> {
	// A continuation can surround the JSON with other user content.
	let retained = body["messages"]
		.as_array()?
		.iter()
		.rev()
		.find_map(|message| {
			let text = message_text_content(&message["content"]);
			let (_, ids) = text.rsplit_once("\"previous_item_ids\":")?;
			serde_json::Deserializer::from_str(ids)
				.into_iter::<Vec<String>>()
				.next()?
				.ok()
		})
		.expect("Summary Stage input identifies the previously retained items");
	Some(say(&json!({
		"retained": retained,
		"labels": [],
		"prose": prose
	})
	.to_string()))
}

fn call(name: &str, args: Value) -> Value {
	json!({"role":"assistant","content":null,"tool_calls":[{
		"id":Uuid::new_v4().to_string(),"type":"function",
		"function":{"name":name,"arguments":args.to_string()}}]})
}

fn root_tool_result(run: &Run, name: &str) -> Option<Value> {
	run.context.events().rev().find_map(|event| match event {
		aidash_domain::context::ContextEvent::Tool { call, result, .. } if call.name == name => {
			Some(receipt(result))
		}
		_ => None,
	})
}

fn script_plan_participant(scenario: &Scenario, content: &'static str, result: Option<&str>) {
	let mut payload = json!({"content":content});
	if let Some(result) = result {
		payload["result"] = json!(result);
	}
	let mut returned = false;
	let responses = scenario.responses.clone();
	scenario.respond_with(move |request| {
		let participant = request["tools"].as_array().is_some_and(|tools| {
			tools
				.iter()
				.any(|tool| tool["function"]["name"] == "work_return")
		});
		if participant {
			if std::mem::replace(&mut returned, true) {
				Some(say(content))
			} else {
				Some(call("work_return", payload.clone()))
			}
		} else if responses.lock().unwrap().is_empty() {
			// The Conductor may wake on the result before the test supplies the
			// next plan revision. Keep its model script valid in that interval.
			Some(call("task_plan_read", json!({})))
		} else {
			None
		}
	});
}

fn document() -> Value {
	json!({"participants":[{"id":"worker","agent":"research@1.0.0","why":"standard"}],
		"threads":[],"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"standard"})
}

/// A board where every member may write: widening adds a member, which adds a
/// writer to the shared Thread (ADR 0193).
fn board_team(members: &[&str], why: &str) -> Value {
	assert!(members.len() >= 3, "a board needs three Participants");
	let asks: Vec<Value> = members
		.iter()
		.flat_map(|a| {
			members
				.iter()
				.filter(move |b| *b != a)
				.map(move |b| json!([a, b]))
		})
		.collect();
	let participants: Vec<Value> = members
		.iter()
		.map(|id| json!({"id":id,"agent":"research@1.0.0","why":"standard"}))
		.collect();
	json!({
		"participants": participants,
		"threads":[{
			"id":"room","participants":members,"writers":members,"ask":asks,"pass":[],
			"wake":"named","why":why
		}],
		"entry_points":["a"],"exit_points":["a"],"why_entry_exit":"standard"
	})
}

/// A hub that asks each spoke. Dropping a spoke removes one writer.
fn star_team(spokes: &[&str], why: &str) -> Value {
	let mut participants = vec![json!({"id":"a","agent":"research@1.0.0","why":"standard"})];
	participants.extend(
		spokes
			.iter()
			.map(|id| json!({"id":id,"agent":"research@1.0.0","why":"standard"})),
	);
	let threads: Vec<Value> = spokes
		.iter()
		.map(|id| {
			json!({
				"id":format!("link-a{id}"),"participants":["a",id],"writers":["a",id],
				"ask":[["a",id]],"pass":[],"why":"standard"
			})
		})
		.collect();
	json!({
		"participants": participants,
		"threads":threads,
		"entry_points":["a"],"exit_points":["a"],"why_entry_exit":why
	})
}

/// A ring whose rounds a person caps through the Tenant execution settings.
fn ring_team(rounds: u64) -> Value {
	json!({
		"participants":[
			{"id":"a","agent":"research@1.0.0","why":"standard"},
			{"id":"b","agent":"research@1.0.0","why":"standard"}
		],
		"threads":[
			{"id":"link-ab","participants":["a","b"],"writers":["a","b"],"ask":[],"pass":[["a","b"]],"why":"standard"},
			{"id":"link-ba","participants":["a","b"],"writers":["a","b"],"ask":[],"pass":[["b","a"]],"back":[{"pair":["b","a"],"rounds":rounds}],"why":"standard"}
		],
		"entry_points":["a"],"exit_points":["a"],"why_entry_exit":"standard"
	})
}

async fn tick(worker: &Harness) {
	// A child activation may still be inside the scheduler's coalescing window.
	if !worker.worker_once().await.unwrap() {
		tokio::time::sleep(std::time::Duration::from_millis(200)).await;
	}
}

impl Scenario {
	async fn open(
		fixture: &common::ApplicationFixture,
		tenant_default: bool,
		script: Vec<Value>,
	) -> Self {
		Self::start(fixture, tenant_default, script, Start::Design).await
	}

	async fn start(
		fixture: &common::ApplicationFixture,
		tenant_default: bool,
		script: Vec<Value>,
		topology: Start,
	) -> Self {
		Self::start_with(fixture, tenant_default, false, script, topology).await
	}

	/// Start the request in a named Scratch Space the requester creates.
	async fn open_in_named_space(fixture: &common::ApplicationFixture, script: Vec<Value>) -> Self {
		Self::start_with(fixture, false, true, script, Start::Design).await
	}

	async fn start_with(
		fixture: &common::ApplicationFixture,
		tenant_default: bool,
		named_space: bool,
		script: Vec<Value>,
		topology: Start,
	) -> Self {
		let runtime = Federation::inject(&fixture.application.context)
			.await
			.unwrap();
		Self::open_on(
			runtime,
			fixture.application.clone(),
			tenant_default,
			false,
			named_space,
			script,
			topology,
		)
		.await
	}

	async fn open_on(
		runtime: Federation,
		app: common::TestApplication,
		tenant_default: bool,
		node_readable: bool,
		named_space: bool,
		script: Vec<Value>,
		topology: Start,
	) -> Self {
		let responses = Arc::new(Mutex::new(VecDeque::from(script)));
		let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
		let responder: Responder = Arc::new(Mutex::new(None));
		let capture = requests.clone();
		let replies = responses.clone();
		let chooser = responder.clone();
		let router = StubRouter::new()
			.route(
				"/v1/chat/completions",
				http::Method::POST,
				upstream_fixtures::reply(move |request: reinhardt::Request| {
					let body: Value = request.json().unwrap();
					capture.lock().unwrap().push(body.clone());
					let (chosen, before) = chooser
						.lock()
						.unwrap()
						.as_mut()
						.map(|choose| choose(&body))
						.unwrap_or_default();
					let response = chosen.or_else(|| replies.lock().unwrap().pop_front());
					async move {
						if let Some(action) = before {
							action.await;
						}
						let Some(message) = response else {
							let tools: Vec<_> = body["tools"]
								.as_array()
								.into_iter()
								.flatten()
								.filter_map(|tool| tool["function"]["name"].as_str())
								.collect();
							let recent: String = body["messages"]
								.as_array()
								.and_then(|messages| messages.last())
								.map(Value::to_string)
								.unwrap_or_default()
								.chars()
								.take(4000)
								.collect();
							eprintln!(
								"No scripted reply for tools {tools:?}, response format {}, last message {recent}",
								body["response_format"]["json_schema"]["name"]
							);
							return reinhardt::Response::internal_server_error();
						};
						provider_reply(message)
					}
				}),
			)
			.into_server_router();
		let provider = upstream_fixtures::upstream(Arc::new(router)).await;
		// Playbook runs carry the results and notices of multiple Tasks as
		// well as requester follow-ups in the same Conductor context.
		let (mut policy, token) = if matches!(topology, Start::Playbook(..)) {
			common::bootstrap_subject_with_window(&runtime, &app, &provider.url, 262_144).await
		} else {
			common::bootstrap_subject(&runtime, &app, &provider.url).await
		};
		policy["subjects"]["bob"] = json!({"kind":"user"});
		let mut bundle = serde_json::from_value(policy).unwrap();
		let node = NodeAddress::derived(runtime.config.deployment.as_str(), "acme");
		aidash_application::registry::system::install_subjects(&mut bundle, &node);
		common::replace_policy(&runtime.store, "acme", json!(bundle)).await;
		if node_readable {
			let (status, setting) = common::request(
				&app,
				&token,
				"PUT",
				&format!("/api/nodes/{}/thread-visibility", node.node),
				json!({"node_readable":true}),
			)
			.await;
			assert_eq!(status, 200, "{setting}");
		}
		let mut start = json!({"request":"Check the report.", "node":node.node});
		let space = if named_space {
			let (status, space) = common::post(
				&app,
				&token,
				"/api/scratch-spaces",
				json!({"node":node.node,"name":"Isolated work"}),
			)
			.await;
			assert_eq!(status, 200, "{space}");
			start["scratch_space_id"] = space["id"].clone();
			Some(serde_json::from_value(space["id"].clone()).unwrap())
		} else {
			None
		};
		let model = json!({"model":{"id":"model","version":"1.0.0"}});
		if tenant_default {
			let admin = common::BrowserMapping::new(&runtime, "acme", "alice").await;
			let path = "/api/tenants/acme/conductor-model";
			let (status, initial) = admin.send("GET", path, Value::Null).await;
			assert_eq!(status, 200, "{initial}");
			assert!(initial["task_model"].is_null());
			let (status, saved) = admin.send("PUT", path, json!({"task_model":model})).await;
			assert_eq!(status, 200, "{saved}");
			assert_eq!(saved["task_model"]["model"], model["model"]);
		} else {
			start["task_model"] = model;
		}
		if let Start::Requester(doc)
		| Start::Conductor(doc)
		| Start::Adapted(doc)
		| Start::Playbook(doc, _) = &topology
		{
			let picked = matches!(topology, Start::Requester(_) | Start::Playbook(_, true));
			let adapted = matches!(topology, Start::Adapted(_) | Start::Playbook(_, false));
			let reference = json!({"id":"report-team","version":"1.0.0"});
			let playbook = if matches!(topology, Start::Playbook(..)) {
				doc.clone()
			} else {
				let team: aidash_domain::topology::Topology =
					serde_json::from_value(doc.clone()).unwrap();
				serde_json::to_value(aidash_domain::playbook::Playbook::from_topology(
					&team,
					"Check a report",
				))
				.unwrap()
			};
			let entry = json!({"id":"report-team","version":"1.0.0","kind":"playbook","name":{"en":"Review"},
				"description":{"en":"Check a report"},"config":playbook});
			let (status, registered) = common::post(&app, &token, "/api/registry", entry).await;
			assert_eq!(status, 200, "{registered}");
			if picked || adapted {
				start["playbooks"] = json!([reference.clone()]);
				start["playbook_use"] = json!(if picked { "as_written" } else { "adapted" });
			}
			if picked {
				let (status, denied) =
					common::post(&app, &token, "/api/threads", start.clone()).await;
				assert_eq!(status, 400, "{denied}");
				assert!(
					denied.to_string().contains("is not approved"),
					"the refusal names the reason: {denied}"
				);
			}
			let (status, approved) = common::post(&app,&token,"/api/authorization/acme/catalog/approvals",
				json!({"node":node.node,"approvals":[{"entry":reference,"expected_revision":0,"enabled":true}]})).await;
			assert_eq!(status, 200, "{approved}");
			let (status, found) =
				common::get(&app, &token, "/api/registry?kind=playbook&query=report").await;
			assert_eq!(status, 200, "{found}");
			assert_eq!(found[0]["id"], "report-team");
		}
		let (status, opened) = if matches!(topology, Start::Configurator) {
			let admin = common::BrowserMapping::new(&runtime, "acme", "alice").await;
			let reference = json!({"id":"settings-model","version":"1.0.0"});
			let entry = json!({"id":reference["id"],"version":reference["version"],"kind":"model",
				"name":{"en":"Settings model"},"description":{"en":"Model for the Configurator"},
				"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":format!("{}/v1",provider.url),
					"context_window":262144,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}});
			let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
			crate::common::register_entry(
				&runtime.registry,
				&tenant,
				serde_json::from_value(entry).unwrap(),
			)
			.await;
			let (status, result) = admin.send("POST","/api/authorization/acme/catalog/approvals",
				json!({"node":node.node,"approvals":[{"entry":reference,"expected_revision":0,"enabled":true}]})).await;
			assert_eq!(status, 200, "{result}");
			start["task_model"] = json!({"model":reference});
			start["request"] = json!("Show the settings for this Tenant.");
			let path = "/api/tenants/acme/configurator/threads";
			let (status, denied) = common::post(&app, &token, path, start.clone()).await;
			assert_eq!(status, 403, "{denied}");
			admin.send("POST", path, start).await
		} else {
			common::post(&app, &token, "/api/threads", start).await
		};
		assert_eq!(status, 200, "{opened}");
		assert_eq!(
			opened["delegation"]["agent_id"],
			aidash_domain::tool::conductor::ID
		);
		let thread = serde_json::from_value(opened["id"].clone()).unwrap();
		let run = aidash_server::database::test_root(async |outside| {
			runtime.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|r| r.thread_id == thread)
		.unwrap()
		.id;
		Self {
			runtime,
			app,
			token,
			thread,
			run,
			space,
			responses,
			requests,
			responder,
			_provider: provider,
		}
	}

	/// Let `choose` answer provider requests ahead of the script.
	fn respond_with(&self, mut choose: impl FnMut(&Value) -> Option<Value> + Send + 'static) {
		*self.responder.lock().unwrap() = Some(Box::new(move |body| (choose(body), None)));
	}

	/// Execute a fixture change after selection and before the HTTP response.
	/// Awaiting it outside the router lock keeps the provider's I/O driver free.
	fn before_reply(&self, mut action: impl FnMut(&Value) -> Option<BeforeReply> + Send + 'static) {
		let mut guard = self.responder.lock().unwrap();
		let mut choose = guard.take().expect("install the scripted router first");
		*guard = Some(Box::new(move |body| {
			let (reply, _) = choose(body);
			(reply, action(body))
		}));
	}

	async fn card(&self) -> Value {
		self.card_as(&self.token).await
	}
	/// Read the card with another Credential, for a scenario that revokes its own.
	async fn card_as(&self, token: &str) -> Value {
		let (status, card) = common::get(
			&self.app,
			token,
			&format!("/api/threads/{}/topology", self.thread),
		)
		.await;
		assert_eq!(status, 200, "{card}");
		card
	}
	async fn until(&self, phase: RunPhase) -> Run {
		self.advance_until(|run| run.phase() == phase).await
	}
	async fn advance_until(&self, reached: impl Fn(&Run) -> bool) -> Run {
		let worker = Harness {
			federation: self.runtime.clone(),
		};
		for _ in 0..50 {
			let run = aidash_server::database::test_root(async |outside| {
				self.runtime
					.store
					.run(outside, &TEST_FIXTURE, self.run)
					.await
			})
			.await
			.unwrap();
			if reached(&run) {
				return run;
			}
			assert!(
				!run.phase().is_terminal(),
				"{:?}: {:?}",
				run.phase(),
				run.causes
			);
			tick(&worker).await;
		}
		let run = aidash_server::database::test_root(async |outside| {
			self.runtime
				.store
				.run(outside, &TEST_FIXTURE, self.run)
				.await
		})
		.await
		.unwrap();
		let last_tool = run.context.events().rev().find_map(|event| match event {
			aidash_domain::context::ContextEvent::Tool { call, result, .. } => {
				Some((&call.name, result))
			}
			_ => None,
		});
		panic!(
			"Run {} did not reach the expected state: phase {:?}, control {:?}, handoff {:?}, team wait {}, last Tool result {last_tool:?}",
			run.id,
			run.phase(),
			run.control,
			run.recovery.handoff_task,
			run.recovery.team_wait,
		);
	}
	async fn attempts(&self) -> i64 {
		let mut tx = begin_fixture_deployment(self.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		let count = sqlx::query_scalar("SELECT count(*) FROM inference_usage WHERE run_id = $1")
			.bind(self.run)
			.fetch_one(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		count
	}
	/// Provider calls the Conductor started, accepted or discarded. Unlike
	/// [`Self::attempts`] this records an attempt before usage exists.
	async fn inference_attempts(&self) -> i64 {
		let mut tx = begin_fixture_deployment(self.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		let count = sqlx::query_scalar("SELECT count(*) FROM inference_attempts WHERE run_id = $1")
			.bind(self.run)
			.fetch_one(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		count
	}
	/// A migrated Run keeps the declaration and tool closure of its own release.
	async fn pin_conductor(&self, version: &str) {
		self.pin_conductor_tools(version, None).await;
	}

	async fn pin_conductor_tools(&self, version: &str, goal_version: Option<&str>) {
		use aidash_application::{
			ports::registry::DefinitionLookup,
			registry::bindings::{catalog::LookupCatalog, resolve_with_model},
		};
		use aidash_domain::registry::Entry;
		use reinhardt::query::{
			Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
		};

		struct Lookup<'a>(&'a aidash_server::registry::Registry);
		#[async_trait::async_trait]
		impl DefinitionLookup for Lookup<'_> {
			async fn definition(
				&mut self,
				id: &str,
				version: &str,
			) -> aidash_application::Result<Entry> {
				if let Some(entry) =
					aidash_domain::registry::bindings::memory_defaults::definition(id, version)?
				{
					return Ok(entry);
				}
				aidash_server::database::test_root(async |outside| {
					self.0
						.get(
							outside,
							&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
							id,
							version,
						)
						.await
				})
				.await
				.map_err(Into::into)
			}
		}

		let store = &self.runtime.store;
		let mut run = aidash_server::database::test_root(async |outside| {
			store.run(outside, &TEST_FIXTURE, self.run).await
		})
		.await
		.unwrap();
		let old = run.context.binding_snapshot.take().unwrap();
		let mut agent = old.agent;
		assert_eq!(agent.id, aidash_domain::tool::conductor::ID);
		agent.version = version.into();
		let mut lookup = Lookup(&self.runtime.registry);
		// A fresh installation leaves out the oldest releases; only an upgraded
		// Registry still holds the rows such a Run pinned. Built-in Memory's own
		// definitions never have rows.
		let mut declared: Vec<Entry> = aidash_application::registry::system::pinned_declarations(
			&aidash_server::bootstrap::registry_validation_for(store),
			store.deployment.as_str(),
		)
		.unwrap()
		.filter(|entry| {
			aidash_domain::registry::bindings::memory_defaults::definition(
				&entry.id,
				&entry.version,
			)
			.unwrap()
			.is_none()
		})
		.collect();
		// A step compares the snapshot with this row, so the older pin goes in both.
		if let Some(pin) = goal_version {
			let entry = declared
				.iter_mut()
				.find(|entry| entry.id == agent.id && entry.version == version)
				.expect("the pinned Conductor is declared");
			let goal = entry.config["bindings"]
				.as_array_mut()
				.unwrap()
				.iter_mut()
				.find(|binding| binding["target"]["id"] == "aidash.goal_propose")
				.unwrap();
			goal["target"]["version"] = json!(pin);
			entry.normalize_agent(store.deployment.as_str()).unwrap();
		}
		// Such rows predate the config constraint, which PostgreSQL never checked
		// against them (`NOT VALID`). The table owner drops it to plant them. Raw
		// DDL because Reinhardt Query has no constraint-drop statement.
		let owner = common::owner_pool(store.pool.fixture_driver()).await;
		sqlx::query("ALTER TABLE registry DROP CONSTRAINT IF EXISTS registry_agent_config")
			.execute(&owner)
			.await
			.unwrap();
		let mut tx = begin_fixture_deployment(store.pool.fixture_driver())
			.await
			.unwrap();
		sqlx::query(
			"INSERT INTO registry (tenant, id, version, kind, metadata) \
			 SELECT 'acme', entry->>'id', entry->>'version', entry->>'kind', entry \
			 FROM jsonb_array_elements($1) entry ON CONFLICT DO NOTHING",
		)
		.bind(json!(declared))
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let entry = lookup.definition(&agent.id, version).await.unwrap();
		let snapshot = resolve_with_model(
			&mut LookupCatalog {
				definitions: &mut lookup,
				node: store.deployment.as_str(),
			},
			&aidash_server::bootstrap::registry_validation_for(store),
			agent,
			&entry,
			false,
			old.task_model.as_ref(),
		)
		.await
		.unwrap();
		run.context.binding_snapshot = Some(Box::new(snapshot));
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let delegation = Query::update()
			.table(Alias::new("delegations"))
			.value_expr(Alias::new("agent_version"), Expr::value(version.to_owned()))
			.and_where(Expr::col("task_id").eq(Expr::value(run.task_id)))
			.to_string(PostgresQueryBuilder);
		let owner = aidash_domain::agent_subject(&run.home_node, &run.agent_id, version);
		assert_eq!(
			aidash_server::database::native::query(&delegation)
				.execute(&mut *tx)
				.await
				.unwrap()
				.rows_affected(),
			1
		);
		if goal_version.is_some() {
			// Use Recheck compares the historical pin with the Catalog definition.
			let historical = Query::update()
				.table(Alias::new("registry"))
				.value(Alias::new("metadata"), json!(entry))
				.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
				.and_where(Expr::col(Alias::new("id")).eq(entry.id.clone()))
				.and_where(Expr::col(Alias::new("version")).eq(version.to_owned()))
				.to_string(PostgresQueryBuilder);
			assert_eq!(
				aidash_server::database::native::query(&historical)
					.execute(&mut *tx)
					.await
					.unwrap()
					.rows_affected(),
				1
			);
		}
		let changed = aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(
				run.task_id,
			)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(Alias::new("owner"), Expr::value(owner))
					.and_where(Expr::col("id").eq(Expr::value(run.task_id)));
			},
		)
		.await
		.unwrap();
		assert_eq!(changed, 1);
		let changed = aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(self.run)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(Alias::new("agent_version"), Expr::value(version.to_owned()))
					.value_expr(Alias::new("context"), Expr::value(json!(run.context)))
					.and_where(Expr::col("id").eq(Expr::value(self.run)));
			},
		)
		.await
		.unwrap();
		assert_eq!(changed, 1);
		tx.commit().await.unwrap();
	}

	async fn followup(&self, text: &str) {
		let (status, msg) = common::post(
			&self.app,
			&self.token,
			&format!("/api/threads/{}/channel-messages", self.thread),
			json!({"content":text,"idempotency_key":Uuid::new_v4()}),
		)
		.await;
		assert_eq!(status, 200, "{msg}");
		test_root(async |outside| {
			aidash_server::apps::workspaces::services::reopening::sweep(outside, &self.runtime)
				.await
		})
		.await
		.unwrap();
	}
}

#[rstest::rstest]
#[tokio::test]
async fn rolling_update_pins_the_local_conducting_guide_for_a_new_run(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_application::registry::system::conductor;
	use aidash_domain::registry::rules::digest;

	let scenario = Scenario::open(&fixture, false, vec![]).await;
	let store = &scenario.runtime.store;
	let [guide, _] = conductor::definitions(store.deployment.as_str()).unwrap();
	let mut other = guide.clone();
	other.config["instructions"] = json!("Guide from another Pod");
	common::store_other_build_declaration(store, &other).await;

	let (status, opened) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/threads",
		json!({
			"request":"Check the updated report.",
			"node":aidash_domain::nodes::NodeName::derived("acme"),
			"task_model":{"model":{"id":"model","version":"1.0.0"}}
		}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	let thread: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
	let run = aidash_server::database::test_root(async |outside| {
		store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.thread_id == thread)
	.unwrap();
	let snapshot = run.context.binding_snapshot.unwrap();
	let pinned = snapshot
		.definitions
		.iter()
		.find(|entry| entry.identity.id == conductor::GUIDE)
		.unwrap();
	assert_eq!(pinned.definition, guide);
	assert_eq!(pinned.digest, digest(&json!(guide)));
}

#[rstest::rstest]
#[tokio::test]
async fn words_only_closes_without_team_and_reopening_uses_the_same_run(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		true,
		vec![
			call("goal_propose", json!({"goal":"Explain the report."})),
			say("The report is ready."),
			say(r#"{"verdict":"met","reason":"The explanation was delivered."}"#),
		],
	)
	.await;
	let card = scenario.card().await;
	assert!(card["topology"].is_null());
	assert!(card["participants"].as_array().unwrap().is_empty());
	scenario.until(RunPhase::Completed).await;
	let card = scenario.card().await;
	assert!(card["topology"].is_null());
	assert_eq!(
		card["conductor"]["goal"]["verdicts"][0]["judgment"]["verdict"],
		"met"
	);
	let store = &scenario.runtime.store;
	aidash_server::semantic::worker::sweep(store).await.unwrap();
	let mut tx = begin_fixture_deployment(store.pool.fixture_driver())
		.await
		.unwrap();
	let learned: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM memory_engine_jobs WHERE input->>'run' = $1 OR input->>'origin_run' = $1)")
		.bind(scenario.run.to_string()).fetch_one(&mut *tx).await.unwrap();
	let bound: bool =
		sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM memory_run_bindings WHERE run_id = $1)")
			.bind(scenario.run)
			.fetch_one(&mut *tx)
			.await
			.unwrap();
	tx.commit().await.unwrap();
	assert!(!learned && !bound);
	for (text, answers, decline) in [
		(
			"An unrelated project",
			vec![say(r#"{"continues":false,"reason":"Different report."}"#)],
			Some("Different report."),
		),
		(
			"Another unrelated project",
			vec![say("bad"), say("unreadable")],
			Some("could not read"),
		),
		(
			"Correct that report",
			vec![say(r#"{"continues":true,"reason":"A correction."}"#)],
			None,
		),
	] {
		let expected = answers.len();
		scenario.responses.lock().unwrap().extend(answers);
		let before = scenario.requests.lock().unwrap().len();
		scenario.followup(text).await;
		{
			let captured = scenario.requests.lock().unwrap();
			assert_eq!(captured.len() - before, expected, "{text}");
			for request in &captured[before..] {
				assert!(request["tools"].as_array().is_none_or(Vec::is_empty));
				assert!(request["messages"].to_string().contains(text));
			}
		}
		if let Some(reason) = decline {
			let (status, page) = common::get(
				&scenario.app,
				&scenario.token,
				&format!("/api/threads/{}/message-history", scenario.thread),
			)
			.await;
			assert_eq!(status, 200, "{page}");
			assert!(
				page["messages"].as_array().unwrap().iter().any(|message| {
					let text = message["message"]["content"].as_str().unwrap();
					text.contains(reason) && text.contains("@T-")
				}),
				"{page}"
			);
		}
	}
	let resumed = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	assert_eq!(resumed.phase(), RunPhase::Thinking);
	assert!(scenario.card().await["conductor"]["goal"]["goal"].is_null());
}

async fn load_agent_discovery(scenario: &Scenario) {
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(call("capability_search", json!({"query":"agent_discover"})));
	let run = scenario
		.advance_until(|run| root_tool_result(run, "capability_search").is_some())
		.await;
	let search = root_tool_result(&run, "capability_search").unwrap();
	let discovery_tool = search["results"]
		.as_array()
		.and_then(|results| {
			results
				.iter()
				.find(|item| item["alias"] == "agent_discover")
		})
		.unwrap_or_else(|| panic!("Agent discovery missing from {search}"));
	scenario.responses.lock().unwrap().push_back(call(
		"capability_load",
		json!({"alias":discovery_tool["alias"]}),
	));
}

#[rstest::rstest]
#[tokio::test]
async fn conductor_discovery_searches_siblings_without_blocking_work(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_domain::run_input::TEAM_NOTICE_PREFIX;

	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	let admin = common::BrowserMapping::new(&scenario.runtime, "acme", "alice").await;
	let (status, sibling) = admin
		.send(
			"POST",
			"/api/tenants/acme/nodes",
			json!({"label":"Sibling"}),
		)
		.await;
	assert_eq!(status, 201, "{sibling}");
	let sibling_name =
		aidash_domain::nodes::NodeName::parse(sibling["name"].as_str().unwrap()).unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: scenario.runtime.store.pool.clone(),
		}
		.set_catalog(
			outside,
			"acme",
			&sibling_name,
			&aidash_domain::registry::EntityRef {
				id: "research".into(),
				version: "1.0.0".into(),
			},
			0,
			true,
			"fixture",
		)
		.await
	}))
	.await
	.unwrap();
	let (status, registered) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/registry",
		json!({
			"id":"sibling-specialist","version":"1.0.0","kind":"agent",
			"name":{"en":"Sibling specialist"},"description":{"en":"Sibling discovery fixture"},
			"capabilities":["sibling-specialty"],"config":{"instructions":"Inspect the report."}
		}),
	)
	.await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = common::post(
		&scenario.app, &scenario.token, "/api/authorization/acme/catalog/approvals",
		json!({"node":sibling_name,"approvals":[{"entry":{"id":"sibling-specialist","version":"1.0.0"},"expected_revision":0,"enabled":true}]}),
	).await;
	assert_eq!(status, 200, "{approved}");

	let (status, visible) =
		common::post(&scenario.app, &scenario.token, "/api/discover", json!({})).await;
	assert_eq!(status, 200, "{visible}");
	assert!(
		visible["agents"].as_array().unwrap().iter().any(|agent| {
			agent["node_id"] == sibling["address"] && agent["entity"]["id"] == "research"
		}),
		"{visible}"
	);
	let (status, current) = common::get(
		&scenario.app,
		&common::administrator_token(&scenario.runtime.store.pool).await,
		"/api/authorization/acme",
	)
	.await;
	assert_eq!(status, 200, "{current}");
	let mut policy = current["bundle"].clone();
	let local = NodeAddress::derived(scenario.runtime.config.deployment.as_str(), "acme");
	let worker = aidash_server::domain::qualified_agent(&local, "research", "1.0.0");
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"worker-cannot-discover-sibling",
		"effect":"deny",
		"subjects":{"ids":[worker]},
		"actions":["federation.discover"],
		"resources":{"kinds":["node"],"ids":[sibling["address"]]}
	}));
	common::replace_policy(&scenario.runtime.store, "acme", policy).await;
	// Summarizing the discovery cards must not consume the next scripted tool call.
	scenario.respond_with(|body| {
		if body["response_format"]["json_schema"]["name"] == "execution_summary" {
			return execution_summary_reply(
				body,
				"Sibling discovery finished. Hand the report to the local researcher.",
			);
		}
		None
	});
	load_agent_discovery(&scenario).await;
	scenario.responses.lock().unwrap().extend([
		call("agent_discover", json!({})),
		call("agent_discover", json!({"node":sibling["address"]})),
		call(
			"agent_discover",
			json!({"node":sibling["address"],"capability":"sibling-specialty"}),
		),
		call("goal_propose", json!({"goal":"Check the report."})),
		call("topology_apply", json!({"document":document().to_string()})),
		call("work_handoff", json!({"instruction":"Check the report."})),
	]);

	let run = scenario.advance_until(|run| run.recovery.team_wait).await;
	// Compaction can remove earlier cards from the working context.
	let journal = test_root(async |outside| {
		aidash_application::ports::execution::ExecutionStore::context_journal(
			&scenario.runtime.store.for_run(TEST_FIXTURE),
			outside,
			run.id,
			1,
			run.context.journal.head,
		)
		.await
	})
	.await
	.unwrap();
	let discoveries = journal
		.iter()
		.filter_map(|entry| match &entry.event {
			aidash_domain::context::ContextEvent::Tool { call, result, .. }
				if call.name == "agent_discover" =>
			{
				Some(aidash_domain::agent_result::payload(result))
			}
			_ => None,
		})
		.collect::<Vec<_>>();
	let home =
		NodeAddress::derived(scenario.runtime.config.deployment.as_str(), "acme").to_string();
	let [default, targeted, specialty] = discoveries.as_slice() else {
		panic!("Expected three discovery results, got {discoveries:?}");
	};
	let cards = default["agents"]
		.as_array()
		.expect("default discovery cards");
	assert!(
		cards
			.iter()
			.any(|card| card["node_id"] == home && card["entity"]["id"] == "research"),
		"{default}"
	);
	assert!(
		cards
			.iter()
			.any(|card| card["node_id"] == sibling["address"]
				&& card["entity"]["id"] == "sibling-specialist"),
		"{default}"
	);
	let targeted = targeted["agents"]
		.as_array()
		.expect("explicit discovery cards");
	assert!(
		targeted
			.iter()
			.any(|card| card["entity"]["id"] == "research"),
		"{targeted:?}"
	);
	assert!(
		targeted
			.iter()
			.all(|card| card["node_id"] == sibling["address"]),
		"{targeted:?}"
	);
	let cards = specialty["agents"].as_array().unwrap();
	assert_eq!(cards.len(), 1, "{specialty}");
	assert_eq!(cards[0]["entity"]["id"], "sibling-specialist");
	assert_eq!(cards[0]["node_id"], sibling["address"]);
	assert_eq!(scenario.card().await["topology"]["revision"], 1);
	let store = &scenario.runtime.store;
	let runs = aidash_server::database::test_root(async |outside| {
		store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	let member = runs
		.iter()
		.find(|run| run.agent_id == "research")
		.expect("the applied Topology parks its Participant");
	// MERGE NOTE: the base harness parks a Participant as soon as the Topology
	// is applied, so a Run with this Agent no longer proves the handoff went
	// through. The handoff itself is the Conductor's Team Notice, which the
	// sibling search must not prevent (#1468 Q87, ADR 0201).
	let handoff_notice = format!("{TEAM_NOTICE_PREFIX}{}:", scenario.run);
	assert!(
		test_root(async |outside| store.run_inputs(outside, &TEST_FIXTURE, member.id).await)
			.await
			.unwrap()
			.iter()
			.any(|input| input.idempotency_key.starts_with(&handoff_notice)),
		"The sibling search must not prevent the local handoff."
	);
}

#[rstest::rstest]
#[tokio::test]
async fn no_handoff_before_goal_and_question_goes_to_the_requester(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("work_handoff", json!({"instruction":"Start now"})),
			call(
				"human_request",
				json!({"kind":"INFORMATION_REQUEST","prompt":"Which report?","participant":"requester"}),
			),
			call(
				"human_request",
				json!({"kind":"INFORMATION_REQUEST","prompt":"Which report?"}),
			),
		],
	)
	.await;
	scenario.until(RunPhase::Waiting).await;
	let card = scenario.card().await;
	assert!(card["topology"].is_null());
	assert_eq!(card["conductor"]["state"], "waiting_on_person");
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, board) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/nodes/{node}/kanban"),
	)
	.await;
	assert_eq!(status, 200, "{board}");
	assert!(
		board["your_turn"]["cards"]
			.as_array()
			.unwrap()
			.iter()
			.any(|c| c["thread_id"] == json!(scenario.thread))
	);
	assert!(
		scenario.requests.lock().unwrap()[1]["messages"]
			.to_string()
			.contains("Goal")
	);
	assert!(
		scenario.requests.lock().unwrap()[2]["messages"]
			.to_string()
			.contains("Omitting the participant field sends the question to the requester")
	);
}

#[rstest::rstest]
#[tokio::test]
async fn applied_team_derives_agent_bindings_and_answers_participant_questions(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = document();
	let mut bad = document();
	bad["participants"][0]["agent"] = json!("missing@1.0.0");
	bad["why_entry_exit"] = json!("");
	let mut missing_ext = document();
	missing_ext["participants"][0] =
		json!({"id":"worker","external_agent":"missing-acp@1.0.0","why":"standard"});
	let plan = json!({"tasks":[
		{
			"id":"produce",
			"deliverable":"Report",
			"completion_criteria":"Report cites its sources",
			"topology":document()
		},
		{
			"id":"verify",
			"deliverable":"Verification",
			"completion_criteria":"Report matches its sources",
			"topology":bad,
			"dependencies":[{"producer":"produce","result":"Report","confirmed_by":{"exit_point":"worker"}}]
		}
	]});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call(
				"topology_check",
				json!({"document":missing_ext.to_string()}),
			),
			call(
				"topology_check",
				json!({"document":plan.to_string(),"task_plan":true}),
			),
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"work_handoff",
				json!({"instruction":"Check the report for errors.","question":null}),
			),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which edition?"}),
			),
			call("work_return", json!({"content":"No errors found."})),
			say("The report is correct."),
			say(
				r#"{"verdict":"not_yet","reason":"Include the result.","unmet_criterion":"The answer states the result","correction":"State the result of the check"}"#,
			),
			say("The participant checked the report and found no errors."),
			say(r#"{"verdict":"met","reason":"The final answer includes the result."}"#),
		],
	)
	.await;
	let waiting = scenario.advance_until(|r| r.recovery.team_wait).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let checked = scenario.requests.lock().unwrap()[2]["messages"].to_string();
	assert!(checked.contains("external_agent_unavailable"), "{checked}");
	let checked_plan = scenario.requests.lock().unwrap()[3]["messages"].to_string();
	assert!(
		checked_plan.contains("/tasks/1/topology/participants/0/agent"),
		"{checked_plan}"
	);
	let attempts = scenario.attempts().await;
	let child = waiting.recovery.team_tasks[0];
	let nested = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.task(outside, &TEST_FIXTURE, child)
			.await
	})
	.await
	.unwrap()
	.thread_id;
	let (status, detail) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{nested}"),
	)
	.await;
	assert_eq!(status, 200, "{detail}");
	assert_eq!(detail.get("card_number"), Some(&Value::Null));
	let active = scenario.card().await;
	assert_eq!(
		active["participants"][0]["current_work"]["id"],
		json!(child)
	);
	let (status, board) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/nodes/{node}/kanban"),
	)
	.await;
	assert_eq!(status, 200, "{board}");
	assert!(
		board["doing"]["cards"]
			.as_array()
			.unwrap()
			.iter()
			.any(|c| c["thread_id"] == json!(scenario.thread)
				&& c.get("shape").is_none()
				&& c["why"] == "standard"
				&& c["participant_count"] == 1),
		"{board}"
	);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let mut answered = false;
	for _ in 0..50 {
		let active = scenario.card().await;
		if !answered && active["participants"][0]["open_questions"] == 1 {
			assert_eq!(active["participants"][0]["state"], "waiting_on_person");
			let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
				.await
				.unwrap();
			let question_id: Uuid = sqlx::query_scalar(
				"SELECT pending_human_request_id FROM task_executions
                 WHERE task_id = $1 AND pending_human_request_id IS NOT NULL",
			)
			.bind(child)
			.fetch_one(&mut *tx)
			.await
			.unwrap();
			tx.commit().await.unwrap();
			let (status, body) = common::post(
				&scenario.app,
				&scenario.token,
				&format!("/api/human-requests/{question_id}/answer"),
				json!({"edition":"current"}),
			)
			.await;
			assert_eq!(status, 200, "{body}");
			answered = true;
		}
		let conductor = aidash_server::database::test_root(async |outside| {
			scenario
				.runtime
				.store
				.run(outside, &TEST_FIXTURE, scenario.run)
				.await
		})
		.await
		.unwrap();
		if !conductor.recovery.team_wait {
			break;
		}
		assert_eq!(
			scenario.attempts().await,
			attempts,
			"The Conductor inferred before its participant returned"
		);
		tick(&worker).await;
	}
	assert!(
		answered,
		"The participant question was not visible on the Card"
	);
	scenario.until(RunPhase::Completed).await;
	let card = scenario.card().await;
	assert_eq!(card["topology"]["revision"], 1);
	assert_eq!(card["participants"][0]["id"], "worker");
	assert_eq!(card["participants"][0]["open_questions"], 0);
	assert_eq!(card["thread_ids"], json!({}));
	// Use the team runtime's stored link map without starting another Node.
	let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let (sent, matched): (i64,i64) = sqlx::query_as("SELECT count(*),count(j.sequence) FROM messages m LEFT JOIN subnode_journal_events j ON j.subnode=$1 AND j.sequence=m.causing_event AND j.dedup_key=m.dedup_key AND j.card=m.trace_id WHERE m.thread_id IN ($1,$2) AND m.idempotency_key LIKE 'team-notice:%'")
		.bind(scenario.thread).bind(nested).fetch_one(&mut *tx).await.unwrap();
	assert!(sent > 0);
	assert_eq!(
		sent, matched,
		"every delivered notice names its event on the Card trace"
	);
	let (dispatches, attributed):(i64,i64) = sqlx::query_as("SELECT count(*),count(*) FILTER (WHERE u.subnode_cost->>'card'=$2::uuid::text AND u.subnode_cost->>'requester'=a.root_subject AND u.subnode_cost->>'participant'='worker' AND u.subnode_cost->'model'->>'id'=u.model_id AND u.subnode_cost->'model'->>'version'=u.model_version) FROM inference_usage u JOIN task_executions r ON r.id=u.run_id JOIN authorization_execution a ON a.run_id=r.id WHERE r.task_id=$1")
		.bind(child).bind(scenario.thread).fetch_one(&mut *tx).await.unwrap();
	assert!(dispatches > 0);
	assert_eq!(
		dispatches, attributed,
		"each Participant dispatch retains the requester's budget attribution"
	);
	tx.commit().await.unwrap();
	let document = json!({
		"participants":[
			{"id":"worker","agent":"research@1.0.0","why":"Checks the report"},
			{"id":"peer","node":"aidash://peer/brave-otter-k3m9q2xa","why":"External service"},
			{"id":"reviewer","person":"requester","why":"Owns the request"}
		],
		"threads":[
			{"id":"worker-peer","participants":["worker","peer"],"writers":["worker","peer"],
			 "ask":[["worker","peer"]],"pass":[],"why":"Ask the external service"},
			{"id":"worker-reviewer","participants":["worker","reviewer"],"writers":["worker","reviewer"],
			 "ask":[],"pass":[],"why":"Share progress with the requester"}
		],
		"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"The worker owns the review"
	});
	let links = std::collections::BTreeMap::from([
		("worker-reviewer".into(), nested),
		("removed".into(), Uuid::new_v4()),
	]);
	aidash_server::authorization::services::execution::testing::replace_projected_topology(
		&scenario.runtime,
		scenario.thread,
		serde_json::from_value(document.clone()).unwrap(),
		links,
	)
	.await
	.unwrap();
	let projection = scenario.card().await;
	assert_eq!(projection["participants"][2]["id"], "reviewer");
	assert_eq!(projection["participants"][2]["open_questions"], 0);
	assert_eq!(projection["thread_ids"], json!({"worker-reviewer":nested}));
	assert_eq!(
		projection["participants"][1],
		json!({"id":"peer","state":"asleep","result":null})
	);
	let missing = std::collections::BTreeMap::from([("worker-reviewer".into(), Uuid::new_v4())]);
	aidash_server::authorization::services::execution::testing::replace_projected_topology(
		&scenario.runtime,
		scenario.thread,
		serde_json::from_value(document).unwrap(),
		missing,
	)
	.await
	.unwrap();
	assert_eq!(scenario.card().await["thread_ids"], json!({}));
	assert_eq!(
		card["conductor"]["goal"]["verdicts"]
			.as_array()
			.unwrap()
			.len(),
		2
	);
}

async fn participant_result(scenario: &Scenario, name: &str) -> Value {
	let harness = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..100 {
		let runs = aidash_server::database::test_root(async |outside| {
			scenario.runtime.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		if let Some(run) = runs.iter().find(|run| run.agent_id == "skill-author")
			&& let Some(result) = run.context.events().find_map(|event| match event {
				aidash_domain::context::ContextEvent::Tool { call, result, .. }
					if call.name == name =>
				{
					Some(receipt(result))
				}
				_ => None,
			}) {
			return result;
		}
		tick(&harness).await;
	}
	panic!("The conducted Participant never completed {name}");
}

#[rstest::rstest]
#[tokio::test]
async fn a_conducted_author_can_read_its_bound_skill_asset(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut team = document();
	team["participants"][0]["agent"] = json!("skill-author@1.0.0");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Read the authoring instructions and checklist."}),
			),
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"work_handoff",
				json!({"instruction":"Read your Skill and its checklist."}),
			),
			call("capability_search", json!({"query":"author guide"})),
		],
	)
	.await;
	let f = &scenario.runtime;
	let address = NodeAddress::derived(f.config.deployment.as_str(), "acme");
	let mut policy: aidash_domain::policy::PolicyBundle =
		serde_json::from_value(common::policy(f.config.deployment.as_str())).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &address);
	let mut policy = json!(policy);
	policy["subjects"][aidash_server::domain::qualified_agent(&address, "skill-author", "1.0.0")] =
		json!({"kind":"agent","node":address.node});
	common::replace_policy(&f.store, "acme", policy).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut author = crate::common::registry_entry(&f.registry, &tenant, "research", "1.0.0").await;
	author.id = "skill-author".into();
	author.binding_normalization = None;
	author.config["bindings"] = json!([{
		"kind":"skill",
		"target":{"registry_deployment":f.config.deployment,"id":"author-guide","version":"1.0.0"},
		"narrow":{}
	}]);
	author.config["exposure"] = json!({"version":"deferred@1"});
	let skill = |id: &str, name: &str| {
		json!({
			"id":id,"version":"1.0.0","kind":"skill","name":{"en":name},
			"description":{"en":"Prepare the requested document."},"schema":{},
			"config":{"instructions":"Check the supporting file before drafting.",
				"files":[{"path":"references/checklist.md","content":"Check both editions against the signed report."}]}
		})
	};
	for entry in [
		skill("author-guide", "Author guide"),
		skill("unrelated-guide", "Unrelated guide"),
		json!(author),
	] {
		let (status, registered) = common::post(
			&scenario.app,
			&scenario.token,
			"/api/registry",
			entry.clone(),
		)
		.await;
		assert_eq!(status, 200, "{registered}");
		let (status, approved) = common::post(
			&scenario.app, &scenario.token, "/api/authorization/acme/catalog/approvals",
			json!({"node":address.node,"approvals":[{"entry":{"id":entry["id"],"version":entry["version"]},"expected_revision":0,"enabled":true}]}),
		).await;
		assert_eq!(status, 200, "{approved}");
	}
	let search = participant_result(&scenario, "capability_search").await;
	let found = search["results"].as_array().expect("capability results");
	assert!(
		!found
			.iter()
			.any(|result| result["name"] == "Unrelated guide")
	);
	let guide = found
		.iter()
		.find(|result| result["name"] == "Author guide")
		.unwrap_or_else(|| panic!("Missing bound Skill in {search}"));
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(call("capability_load", json!({"alias":guide["alias"]})));
	let loaded = participant_result(&scenario, "capability_load").await;
	assert_eq!(loaded["status"], "loaded", "{loaded}");
	scenario.responses.lock().unwrap().push_back(call(
		"skill_asset_read",
		json!({"alias":guide["alias"],"path":"references/checklist.md"}),
	));
	let asset = participant_result(&scenario, "skill_asset_read").await;
	assert_eq!(
		asset["content"], "Check both editions against the signed report.",
		"{asset}"
	);
	assert!(scenario.requests.lock().unwrap().iter().any(|request| {
		request["messages"]
			.to_string()
			.contains("Check the supporting file before drafting.")
			&& request["tools"].to_string().contains("skill_asset_read")
	}));
}

#[rstest::rstest]
#[tokio::test]
async fn the_conducted_goal_uses_the_delegated_runs_shell_result(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = document();
	let scenario = Scenario::open(
		&fixture,
		true,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Check the report with `verify-report`."}),
			),
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"work_handoff",
				json!({"instruction":"Run the verification."}),
			),
			call("work_return", json!({"content":"Report verified."})),
			say("The participant verified the report."),
			say(r#"{"verdict":"met","reason":"The recorded verification succeeded."}"#),
		],
	)
	.await;
	let root = scenario.advance_until(|run| run.recovery.team_wait).await;
	let child = root.recovery.team_tasks[0];
	let store = &scenario.runtime.store;
	let credential = common::issued_credential(store, "acme", "alice").await;
	let credential_id: Uuid =
		serde_json::from_value(credential["credential"]["id"].clone()).unwrap();
	let mut tx = begin_fixture_deployment(store.pool.fixture_driver())
		.await
		.unwrap();
	// Substitute a durable runner result so the worker and judge run without a Pod.
	let area = Uuid::new_v4();
	let area_inserted = sqlx::query(
		"INSERT INTO core_execution_scopes (id,tenant,home_node,agent_id,owner,thread_id,state)
		 SELECT $1,tenant,home_node,agent_id,'alice',thread_id,'running'
		 FROM task_executions WHERE task_id = $2",
	)
	.bind(area)
	.bind(child)
	.execute(&mut *tx)
	.await
	.unwrap();
	assert_eq!(area_inserted.rows_affected(), 1);
	let operation = sqlx::query(
		"INSERT INTO core_operations
		 (id,area_id,run_id,tenant,principal,credential_id,subjects,request_key,digest,kind,state,
		  epoch,generation,revision,policy_revision,input,result)
		 SELECT $1,$2,id,tenant,'alice',$3,'[]',$1::text,'fixture','shell','completed',1,1,1,1,$4,$5
		 FROM task_executions WHERE task_id = $6",
	)
	.bind(Uuid::new_v4())
	.bind(area)
	.bind(credential_id)
	.bind(json!({"command":"verify-report"}))
	.bind(json!({"exit_code":0,"preview":"verified 12 report entries"}))
	.bind(child)
	.execute(&mut *tx)
	.await
	.unwrap();
	assert_eq!(operation.rows_affected(), 1);
	tx.commit().await.unwrap();

	scenario.until(RunPhase::Completed).await;
	assert_eq!(
		scenario.card().await["conductor"]["goal"]["verdicts"][0]["judgment"]["verdict"],
		"met"
	);
	let requests = scenario.requests.lock().unwrap();
	assert!(requests.iter().any(|request| {
		let messages = request["messages"].to_string();
		messages.contains("aidash_captured_shell_results")
			&& messages.contains("verified 12 report entries")
	}));
}

#[rstest::rstest]
#[tokio::test]
async fn an_archived_card_refuses_a_message_before_the_judge(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Explain the report."})),
			say("The report is ready."),
			say(r#"{"verdict":"met","reason":"Answered."}"#),
		],
	)
	.await;
	scenario.until(RunPhase::Completed).await;
	let store = &scenario.runtime.store;
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			scenario.thread,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("closed_at"),
					reinhardt::query::Expr::cust("now() - interval '32 days'"),
				)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(scenario.thread)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(outside, store).await
	}))
	.await
	.unwrap();
	assert_eq!(scenario.card().await["can_write"], false);
	let before = scenario.requests.lock().unwrap().len();
	let (status, msg) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/channel-messages", scenario.thread),
		json!({"content":"Please correct the report.","idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 409, "{msg}");
	test_root(async |outside| {
		aidash_server::apps::workspaces::services::reopening::sweep(outside, &scenario.runtime)
			.await
	})
	.await
	.unwrap();
	assert_eq!(scenario.requests.lock().unwrap().len(), before);
}

#[rstest::rstest]
#[tokio::test]
async fn only_a_reader_can_take_the_person_seat_and_receive_a_question(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut team = document();
	team["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"reviewer","person":"requester","why":"The requester must review it."}));
	team["threads"] = json!([{"id":"review","participants":["worker","reviewer"],"writers":["worker","reviewer"],"ask":[],"pass":[],"why":"Review the report."}]);
	let mut private = team.clone();
	private["participants"][1]["person"] = json!("bob");
	let mut missing_ext = document();
	missing_ext["participants"][0] =
		json!({"id":"worker","external_agent":"missing-acp@1.0.0","why":"standard"});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the report."})),
			call("topology_check", json!({"document":private.to_string()})),
			call(
				"topology_check",
				json!({"document":missing_ext.to_string()}),
			),
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"human_request",
				json!({"participant":"reviewer","kind":"QUESTION","prompt":"Is the report complete?"}),
			),
			say("The reviewer confirmed the report."),
			say(r#"{"verdict":"met","reason":"The requester reviewed it."}"#),
		],
	)
	.await;
	let waiting = scenario.until(RunPhase::Waiting).await;
	let requests = scenario.requests.lock().unwrap().clone();
	assert!(
		requests[2]["messages"]
			.to_string()
			.contains("person_unavailable")
	);
	assert!(
		requests[3]["messages"]
			.to_string()
			.contains("external_agent_unavailable")
	);
	let aidash_domain::RunState::Waiting(wait) = waiting.state else {
		panic!("expected the reviewer question")
	};
	let request = wait.request_id().unwrap();
	let card = scenario.card().await;
	assert!(
		card["participants"]
			.as_array()
			.unwrap()
			.iter()
			.any(|p| p["id"] == "reviewer"
				&& p["state"] == "waiting_on_person"
				&& p["current_work"].is_null())
	);
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, board) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/nodes/{node}/kanban"),
	)
	.await;
	assert_eq!(status, 200, "{board}");
	assert!(
		board["your_turn"]["cards"]
			.as_array()
			.unwrap()
			.iter()
			.any(|c| c["thread_id"] == json!(scenario.thread)
				&& c["open_questions"] == 1
				&& c["participant_count"] == 2
				&& c["why"] == "standard")
	);
	let (status, answer) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/human-requests/{request}/answer"),
		json!({"approved":true}),
	)
	.await;
	assert_eq!(status, 200, "{answer}");
	assert_eq!(answer["answered_by"], "alice");
	scenario.until(RunPhase::Completed).await;
}

// Pause the first completion at the Home boundary, then lose the first
// successful response. Both requests go through the real authenticated route.
#[derive(Default)]
struct CompletionFault {
	entered: tokio::sync::Notify,
	resume: tokio::sync::Notify,
	lost: std::sync::atomic::AtomicBool,
	sends: Mutex<Vec<Value>>,
}

#[derive(Clone)]
struct CompletionMiddleware(Arc<CompletionFault>);

#[async_trait::async_trait]
impl reinhardt::http::Middleware for CompletionMiddleware {
	async fn process(
		&self,
		request: reinhardt::Request,
		next: Arc<dyn reinhardt::http::Handler>,
	) -> reinhardt::http::ViewResult<reinhardt::Response> {
		if !request.uri.path().ends_with("/scoped/execution/commands") {
			return next.handle(request).await;
		}
		let input: Value = request.json().unwrap();
		if input["operation"] != "run_message_complete" {
			return next.handle(request).await;
		}
		let attempt = {
			let mut sends = self.0.sends.lock().unwrap();
			sends.push(input["data"].clone());
			sends.len()
		};
		if attempt == 1 {
			self.0.entered.notify_one();
			self.0.resume.notified().await;
		}
		let response = next.handle(request).await?;
		if attempt == 2 && response.status.is_success() {
			self.0
				.lost
				.store(true, std::sync::atomic::Ordering::Release);
			return Ok(
				reinhardt::Response::new(http::StatusCode::SERVICE_UNAVAILABLE)
					.with_json(&json!({"error":"fixture lost the Home receipt"}))
					.unwrap(),
			);
		}
		Ok(response)
	}
}

#[rstest::fixture]
fn completion_fault() -> Arc<CompletionFault> {
	Arc::default()
}

fn completion_transform(enabled: bool, fault: Arc<CompletionFault>) -> common::RouterTransform {
	Arc::new(move |router| {
		if enabled {
			router.with_middleware(CompletionMiddleware(fault.clone()))
		} else {
			router
		}
	})
}

#[rstest::rstest]
#[case::conductor(false, false, false, false, false, false, false)]
#[case::team_member(true, false, false, false, false, false, false)]
#[case::hidden_home_child(true, false, false, false, false, true, false)]
#[case::planned_node(false, true, false, false, false, false, false)]
#[case::planned_node_with_input(false, true, true, false, false, false, false)]
#[case::host_return_to_node(false, true, false, true, false, false, false)]
#[case::queue_to_node(false, false, false, false, true, false, false)]
#[case::lost_receipt_after_expiry(true, false, false, false, false, true, true)]
#[tokio::test]
async fn node_handoff_requires_both_sides_and_keeps_the_receivers_card_private(
	#[case] by_member: bool,
	#[case] planned: bool,
	#[case] with_input: bool,
	#[case] host_return: bool,
	#[case] via_queue: bool,
	#[case] hidden_home_child: bool,
	#[case] expire_grant: bool,
	completion_fault: Arc<CompletionFault>,
	#[future]
	#[from(common::native_peer)]
	#[with("aidash://execution-test", completion_transform(hidden_home_child, completion_fault.clone()))]
	home: common::PeerFixture,
	#[future]
	#[from(common::native_peer)]
	#[with("aidash://receiving-node")]
	receiver: common::PeerFixture,
) {
	use aidash_domain::tool::conductor;
	// Two concurrent pairs of Nodes can exhaust the peer request deadline
	// under coverage. Start each pair only after the previous pair shuts down.
	static PAIR: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
	let _pair = PAIR.lock().await;
	let home = home.await;
	let receiver = receiver.await;
	let (a, _, _) = home.runtime.parts();
	let (b, _, _) = receiver.runtime.parts();
	let aa = home.application;
	let ba = receiver.application;
	let an = NodeAddress::derived(a.config.deployment.as_str(), "acme");
	let bn = NodeAddress::derived(b.config.deployment.as_str(), "acme");
	let goal = "Review only the twelve receipts.";
	let doc = |node: &NodeAddress| json!({"participants":[{"id":"auditor","node":node,"why":"The supplier keeps the receipts."}],"threads":[],"entry_points":["auditor"],"exit_points":["auditor"],"why_entry_exit":"Return the audit."});
	let mut team = doc(&bn);
	if by_member {
		team["participants"]
			.as_array_mut()
			.unwrap()
			.push(document()["participants"][0].clone());
		team["threads"] = json!([{"id":"audit","participants":["worker","auditor"],"writers":["worker","auditor"],"ask":[["worker","auditor"]],"pass":[],"why":"Ask for the supplier audit."}]);
		team["entry_points"] = json!(["worker"]);
		team["exit_points"] = json!(["worker"]);
	}
	if host_return {
		team["participants"]
			.as_array_mut()
			.unwrap()
			.push(document()["participants"][0].clone());
		team["threads"] = json!([{"id":"audit","participants":["worker","auditor"],"writers":["worker","auditor"],"ask":[],"pass":[["worker","auditor"]],"why":"Pass evidence."}]);
		team["entry_points"] = json!(["worker"]);
	}
	if via_queue {
		team["participants"].as_array_mut().unwrap().extend([
			document()["participants"][0].clone(),
			json!({"id":"finish","agent":"research@1.0.0","why":"Check the draft."}),
		]);
		team["entry_points"] = json!(["worker"]);
		team["threads"] = json!([
			{"id":"checks","participants":["worker","finish"],"writers":["worker"],"ask":[],"pass":[["worker","finish"]],"why":"Submit for checking."},
			{"id":"audit","participants":["finish","auditor"],"writers":["finish"],"ask":[],"pass":[["finish","auditor"]],"why":"Submit the manifest."}
		]);
		team["load_balancing"] = json!([{"queue":"checks","members":["finish"],"completion_criteria":"Check the report.","why":"Independent review."}]);
	}
	let mut script = vec![call("goal_propose", json!({"goal":goal}))];
	if with_input {
		let local = json!({"revision":0,"operations":[{"operation":"append","task":{
			"id":"intake","deliverable":"The unshared receipt version records 900 yen.","completion_criteria":"Return the signed receipt.",
			"topology":document()
		}}]});
		script.push(call(
			"task_plan_apply",
			json!({"document":local.to_string()}),
		));
	} else if planned {
		let deliverable = if host_return {
			"The unshared receipt version records 900 yen."
		} else {
			"Check the twelve receipts."
		};
		let change = json!({
			"revision":0,"operations":[{"operation":"append","task":{
				"id":"audit","deliverable":deliverable,"completion_criteria":"Report discrepancies with evidence.",
				"topology":team
			}}]
		});
		script.push(call(
			"task_plan_apply",
			json!({"document":change.to_string()}),
		));
	} else {
		script.extend([
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"work_handoff",
				json!({"instruction":"Check the twelve receipts."}),
			),
		]);
	}
	if by_member {
		script.push(call(
			"ask",
			json!({"thread":"audit","to":"auditor","content":"Audit the twelve receipts."}),
		));
	}
	if via_queue {
		script.extend([
			call("pass", json!({"content":"Review the twelve receipts."})),
			say("Verified all receipt amounts."),
			say(r#"{"verdict":"met","reason":"All amounts were checked."}"#),
		]);
	}
	let scenario = Scenario::open_on(
		a.clone(),
		aa.clone(),
		false,
		false,
		false,
		script,
		Start::Design,
	)
	.await;
	if with_input {
		script_plan_participant(
			&scenario,
			"The signed receipt version records 120 yen.",
			Some("signed receipt"),
		);
	}

	if host_return || via_queue {
		scenario.respond_with(move |request| {
			if let Some(read) = required_read(request)
				.or_else(|| catch_up_reply(request, "Reviewing the receipts."))
			{
				return Some(read);
			}
			if via_queue {
				return None;
			}
			request["tools"]
				.as_array()
				.is_some_and(|tools| {
					tools
						.iter()
						.any(|tool| tool["function"]["name"] == "work_return")
				})
				.then(|| say("The signed receipt version records 120 yen."))
		});
	}

	// The receiving Conductor needs its own scripted queue: the two Nodes'
	// model requests must not consume each other's responses.
	let receiver_responses = Arc::new(Mutex::new(VecDeque::<Value>::new()));
	let receiver_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
	let receiver_queue = receiver_responses.clone();
	let receiver_capture = receiver_requests.clone();
	let receiver_router = StubRouter::new()
		.route(
			"/v1/chat/completions",
			http::Method::POST,
			upstream_fixtures::reply(move |request: reinhardt::Request| {
				receiver_capture
					.lock()
					.unwrap()
					.push(request.json().unwrap());
				let response = receiver_queue.lock().unwrap().pop_front();
				async move {
					let Some(message) = response else {
						return reinhardt::Response::internal_server_error();
					};
					let finish = if message["tool_calls"].is_array() {
						"tool_calls"
					} else {
						"stop"
					};
					reinhardt::Response::ok()
						.with_json(&json!({"choices":[{"index":0,"finish_reason":finish,"message":message}],"usage":{"prompt_tokens":12,"completion_tokens":5}}))
						.unwrap()
				}
			}),
		)
		.into_server_router();
	let _receiver_provider = upstream_fixtures::upstream(Arc::new(receiver_router)).await;
	// A receiving Run uses the strictest Data Protection policy for remote work.
	b.store
		.keyless
		.declare_hosted_origin_of(&_receiver_provider.url)
		.unwrap();
	let (policy, bt) = common::bootstrap_subject(&b, &ba, &_receiver_provider.url).await;
	let mut policy = serde_json::from_value(policy).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &bn);
	common::replace_policy(&b.store, "acme", json!(policy)).await;
	let admin = common::BrowserMapping::new(&b, "acme", "alice").await;
	let (status, body) = admin
		.send(
			"PUT",
			"/api/tenants/acme/conductor-model",
			json!({"task_model":{"model":{"id":"model","version":"1.0.0"}}}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	common::register_pair((&a, &aa, "acme"), (&b, &ba, "acme")).await;
	let credential = common::issued_credential(&b.store, "acme", "alice").await;
	let (status,body)=common::set_peer_mapping(&b,"acme","alice",json!({"node":bn.node,"source_node":an,"source_subject":"alice","credential_id":credential["credential"]["id"],"enabled":true,"expected_revision":0})).await;
	assert_eq!(status, 200, "{body}");
	let inspect = json!({"agent":{"id":conductor::ID,"version":conductor::VERSION},"requirements":{},"tool_request":["*"]});
	let (status, refused) = common::peer_request(
		&ba,
		(&a, "acme"),
		&bn,
		"alice",
		"/federation/v0.1/scoped/execution/inspect",
		inspect.clone(),
	)
	.await;
	assert_eq!(status, 403, "{refused}");
	for (f, local, other) in [(&a, &an, &bn), (&b, &bn, &an)] {
		let admin = common::BrowserMapping::new(f, "acme", "alice").await;
		let other = other.to_string().replace(':', "%3A").replace('/', "%2F");
		let path = format!(
			"/api/tenants/acme/nodes/{}/registrations/{other}/tool-lists",
			local.node
		);
		let (status, body) = admin
			.send(
				"PUT",
				&path,
				json!({"revision":1,"request":{"tools":["*"],"hosts":[]},"allowance":["*"],"block":[]}),
			)
			.await;
		assert_eq!(status, 200, "{body}");
	}
	let mut legacy = inspect.clone();
	legacy["tool_request"] = json!(["subnode_*"]);
	let (status, denied) = common::peer_request(
		&ba,
		(&a, "acme"),
		&bn,
		"alice",
		"/federation/v0.1/scoped/execution/inspect",
		legacy,
	)
	.await;
	assert_eq!(status, 403, "{denied}");
	let (status, accepted) = common::peer_request(
		&ba,
		(&a, "acme"),
		&bn,
		"alice",
		"/federation/v0.1/scoped/execution/inspect",
		inspect,
	)
	.await;
	assert_eq!(status, 200, "{accepted}");
	// Reading and deciding a delivery call back into the Home as the mapped subject.
	if with_input || host_return || via_queue {
		let credentials = common::issued_credential(&a.store, "acme", "alice").await;
		let (status, mapping) = common::set_peer_mapping(
			&a,
			"acme",
			"alice",
			json!({
				"node":an.node,"source_node":bn,"source_subject":"alice",
				"credential_id":credentials["credential"]["id"],"enabled":true,"expected_revision":0
			}),
		)
		.await;
		assert_eq!(status, 200, "{mapping}");
	}
	let pinned = if with_input {
		let worker = Harness {
			federation: a.clone(),
		};
		let mut pinned = None;
		for _ in 0..45 {
			let card = scenario.card().await;
			let result = &card["task_plan"]["results"][0];
			if let Some(version) = result.get("version") {
				pinned = Some((version.clone(), result["thread"].clone()));
				break;
			}
			tick(&worker).await;
		}
		let (selected, producer) = pinned.expect("the local Exit Point confirms its result");
		let producer: Uuid = serde_json::from_value(producer).unwrap();
		let unshared: Uuid =
			sqlx::query_scalar("SELECT id FROM messages WHERE thread_id=$1 AND content LIKE $2")
				.bind(producer)
				.bind("%The unshared receipt version records 900 yen.%")
				.fetch_one(a.store.pool.fixture_driver())
				.await
				.expect("the worker received an unrelated message in the same Thread");
		let change = json!({"revision":1,"operations":[{"operation":"append","task":{
			"id":"audit","deliverable":"Check the twelve receipts.","completion_criteria":"Report discrepancies with evidence.",
			"topology":team,"dependencies":[{
				"producer":"intake","result":"signed receipt","confirmed_by":{"exit_point":"worker"},"version":selected
			}]
		}}]});
		scenario.responses.lock().unwrap().push_back(call(
			"task_plan_apply",
			json!({"document":change.to_string()}),
		));
		Some((selected, unshared))
	} else {
		None
	};
	let waiting = scenario
		.advance_until(|run| common::awaited_tool_call(run).is_some())
		.await;
	let (approval, _) =
		common::awaited_tool_call(&waiting).expect("the requester must approve a Node seat");
	assert!(scenario.card().await["topology"].is_null());
	let (status, decision) =
		common::decide_tool_call(&aa, &scenario.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decision}");
	let source = Harness {
		federation: a.clone(),
	};
	let mut dispatch_deadline = None;
	let mut ticks = 0;
	let received = loop {
		let runs = aidash_server::database::test_root(async |outside| {
			b.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		if let Some(run) = runs.into_iter().find(|r| r.agent_id == conductor::ID) {
			break run;
		}
		// The Card Writer dispatches a Host Return after committing the
		// member's completion. Wait for activation without advancing the
		// awakened Conductor into another, unscripted model turn.
		if host_return
			&& dispatch_deadline.is_none()
			&& aidash_server::database::test_root(async |outside| {
				a.store.runs(outside, &TEST_FIXTURE).await
			})
			.await
			.unwrap()
			.iter()
			.any(|run| run.agent_id == "research" && run.phase() == RunPhase::Completed)
		{
			dispatch_deadline =
				Some(tokio::time::Instant::now() + std::time::Duration::from_secs(90));
		}
		if let Some(deadline) = dispatch_deadline {
			assert!(
				tokio::time::Instant::now() < deadline,
				"the Host Return activates its receiving Conductor"
			);
			tokio::time::sleep(std::time::Duration::from_millis(200)).await;
			continue;
		}
		assert!(ticks < 45, "receiver starts its Conductor");
		ticks += 1;
		// The asking side may be parked while the grant travels; keep polling
		// the receiver instead of failing on an idle worker tick.
		tick(&source).await;
		if via_queue || host_return {
			// Both Host Return and a settled item journal a pending Node
			// delivery. Drive its post-commit dispatcher even when the
			// source worker has more runnable work.
			Box::pin(aidash_server::authorization::services::execution::testing::work_queue_evaluation_pass(
				&a, Utc::now(),
			))
			.await
			.unwrap();
		}
	};
	let child = received.task_id;
	let via_queue_delivery = if via_queue {
		let source_task = aidash_server::database::test_root(async |outside| {
			a.store.task(outside, &TEST_FIXTURE, child).await
		})
		.await
		.unwrap();
		assert!(
			source_task
				.description
				.contains("Verified all receipt amounts."),
			"{source_task:?}"
		);
		// A direct Pass carries a delivery reference. The wave belongs to
		// the source queue and is not a second manifest sent to the Node.
		let delivery: Uuid = *conductor_requests::delivery_refs(&source_task.description)
			.first()
			.expect("Node receives the released result reference");
		let route: Value = aidash_server::database::native::query_scalar(
			&Query::select()
				.column("node_handoff")
				.from("tasks")
				.and_where(Expr::col("id").eq(Expr::value(child)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(a.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		assert_eq!(route["delivery_refs"], json!([delivery]));
		let card = scenario.card().await;
		let queue = &card["work_queues"][0];
		assert_eq!(queue["completed"], 1);
		assert!(
			queue["items"][0]["wave"]
				.as_str()
				.is_some_and(|wave| !wave.is_empty()),
			"{queue}"
		);
		Some(delivery)
	} else {
		None
	};
	let asker_id = if by_member {
		let runs = aidash_server::database::test_root(async |outside| {
			a.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		runs.iter()
			.find(|r| r.agent_id == "research")
			.expect("asking team member")
			.id
	} else {
		scenario.run
	};
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let source_card: Uuid = aidash_server::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("node_handoff_card_id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(child)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(a.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	if planned {
		let card = scenario.card().await;
		assert_eq!(
			card["task_plan"]["plan"]["revision"],
			if with_input { 2 } else { 1 }
		);
		assert_eq!(
			card["task_plan"]["plan"]["entries"]["audit"]["execution"],
			"running"
		);
		assert_eq!(card["task_plan"]["cards"]["audit"], json!(source_card));
		assert_ne!(source_card, scenario.thread);
	} else {
		assert_eq!(source_card, scenario.thread);
	}
	assert_eq!(received.agent_id, conductor::ID);
	let history_path = format!(
		"/api/threads/{}/topology/history?limit=100",
		scenario.thread
	);
	if !planned {
		let (status, history) = common::get(&aa, &scenario.token, &history_path).await;
		assert_eq!(status, 200, "{history}");
		let frames = history["events"].as_array().unwrap();
		assert!(
			frames
				.iter()
				.filter_map(|event| event["snapshot"]["participants"].as_array())
				.flatten()
				.any(|seat| {
					seat["id"] == "auditor"
						&& seat["state"] == "awake"
						&& seat["result"].is_null()
						&& seat.get("current_work").is_none()
				}),
			"{history}"
		);
	}
	let run_id = received.id;
	let (status, board) = common::get(&ba, &bt, &format!("/api/nodes/{}/kanban", bn.node)).await;
	assert_eq!(status, 200, "{board}");
	let card = board["planning"]["cards"]
		.as_array()
		.unwrap()
		.iter()
		.find(|c| c["from_another_node"] == true)
		.expect("marked receiving Card");
	let thread = card["thread_id"].as_str().unwrap();
	assert_ne!(thread, scenario.thread.to_string());
	let (status, detail) = common::get(&ba, &bt, &format!("/api/threads/{thread}/topology")).await;
	assert_eq!(status, 200, "{detail}");
	assert_eq!(detail["conductor"]["goal"]["goal"], goal);
	let (status, absent) = common::get(
		&aa,
		&scenario.token,
		&format!("/api/threads/{thread}/topology"),
	)
	.await;
	assert!(matches!(status, 403 | 404), "{absent}");
	let (status, denied) = common::get(
		&ba,
		&scenario.token,
		&format!("/api/threads/{thread}/topology"),
	)
	.await;
	assert!(matches!(status, 401 | 403 | 404), "{denied}");
	let pinned = if host_return {
		let handed = aidash_server::database::test_root(async |outside| {
			a.store.task(outside, &TEST_FIXTURE, child).await
		})
		.await
		.unwrap();
		let reference =
			conductor_requests::quoted_fields(&handed.description, "host_returned").unwrap();
		assert_eq!(reference["returned_by"], "host");
		let selected = &reference["completion_message_id"];
		let worker = aidash_server::database::test_root(async |outside| {
			a.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|r| r.agent_id == "research")
		.unwrap();
		let unshared: Uuid = aidash_server::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from("messages")
				.and_where(Expr::col("thread_id").eq(Expr::value(worker.thread_id)))
				.and_where(
					Expr::col("content").like("%The unshared receipt version records 900 yen.%"),
				)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(a.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		Some((selected.clone(), unshared))
	} else {
		pinned
	};
	if let Some((selected, unshared)) = pinned {
		receiver_responses.lock().unwrap().extend([
			call("thread_read", json!({"kind":"message","id":selected})),
			call("thread_read", json!({"kind":"message","id":unshared})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Verify the currency."}),
			),
		]);
		let worker = Harness {
			federation: b.clone(),
		};
		for _ in 0..40 {
			if receiver_requests.lock().unwrap().len() >= 3 {
				break;
			}
			tick(&worker).await;
		}
		let requests = receiver_requests.lock().unwrap().clone();
		assert!(requests.len() >= 3, "{requests:?}");
		let messages = requests[2]["messages"].to_string();
		assert!(
			messages.contains("The signed receipt version records 120 yen."),
			"{messages}"
		);
		assert!(
			!messages.contains("The unshared receipt version records 900 yen."),
			"{messages}"
		);
		let grant: Uuid =
			sqlx::query_scalar("SELECT grant_id FROM authorization_remote_admissions WHERE id=$1")
				.bind(run_id)
				.fetch_one(b.store.pool.fixture_driver())
				.await
				.unwrap();
		let (status, response) = common::peer_request(
			&aa, (&b, "acme"), &an, "alice", "/federation/v0.1/scoped/execution/commands",
			json!({"grant_id":grant,"admission_id":run_id,"operation":"thread_record","data":{"kind":"message","id":unshared}}),
		).await;
		assert!(matches!(status, 403 | 404), "{status}: {response}");
		return;
	}
	if planned {
		use aidash_server::authorization::services::execution::StepAuthority;
		let root = aidash_server::database::test_root(async |outside| {
			a.store.run(outside, &TEST_FIXTURE, scenario.run).await
		})
		.await
		.unwrap();
		let authority = test_root(async |outside| StepAuthority::begin(outside, &a, &root).await)
			.await
			.unwrap();
		let stop = json!({
			"revision":1,"operations":[{"operation":"stop","id":"audit","reason":"The audit was withdrawn."}]
		});
		let stopped = authority
			.task_plan_call(
				&a,
				&root,
				"task_plan_apply",
				json!({"document":stop.to_string()}),
				"stop-audit",
			)
			.await
			.unwrap();
		assert_eq!(stopped["revision"], 2, "{stopped}");
		let replacement = json!({
			"revision":2,"operations":[{"operation":"replace","id":"audit","reason":"Use a different audit plan."}]
		});
		let replace_arguments = json!({"document":replacement.to_string()});
		let refused = authority
			.task_plan_call(
				&a,
				&root,
				"task_plan_apply",
				replace_arguments.clone(),
				"early-replace-audit",
			)
			.await
			.unwrap();
		assert_eq!(
			refused["violations"][0]["code"], "task_stop_pending",
			"{refused}"
		);
		drop(authority);
		assert_eq!(
			scenario.card().await["task_plan"]["plan"]["entries"]["audit"]["execution"],
			"stopping"
		);

		let remote_worker = Harness {
			federation: b.clone(),
		};
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
		loop {
			test_root(async |outside| {
				aidash_server::generation::provision::reconcile(outside, &a).await
			})
			.await
			.unwrap();
			let execution =
				scenario.card().await["task_plan"]["plan"]["entries"]["audit"]["execution"].clone();
			if execution == "stopped" {
				break;
			}
			assert_eq!(execution, "stopping");
			assert!(
				tokio::time::Instant::now() < deadline,
				"The remote Task did not settle"
			);
			tick(&remote_worker).await;
			tokio::time::sleep(std::time::Duration::from_millis(100)).await;
		}
		let remote = aidash_server::database::test_root(async |outside| {
			b.store.run(outside, &TEST_FIXTURE, run_id).await
		})
		.await
		.unwrap();
		assert_eq!(remote.control, aidash_domain::RunControl::Cancelled);
		assert!(remote.phase().is_terminal());
		let root = aidash_server::database::test_root(async |outside| {
			a.store.run(outside, &TEST_FIXTURE, scenario.run).await
		})
		.await
		.unwrap();
		let authority = test_root(async |outside| StepAuthority::begin(outside, &a, &root).await)
			.await
			.unwrap();
		let replaced = authority
			.task_plan_call(
				&a,
				&root,
				"task_plan_apply",
				replace_arguments,
				"replace-audit",
			)
			.await
			.unwrap();
		assert_eq!(replaced["revision"], 3, "{replaced}");
		return;
	}
	// A received Conductor must use its receiver authority and publish only
	// to the receiving Card, even when a response also calls a tool.
	let interim = "Reviewing the local receipts.";
	let unguarded =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::federation::Home::new(b.clone(), received.clone())
				.response_message(outside, Uuid::new_v4(), 0, "unguarded", interim)
				.await
		}))
		.await;
	assert!(
		matches!(
			unguarded,
			Err(aidash_server::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted
			))
		),
		"{unguarded:?}"
	);
	let mut check = call("topology_check", json!({"document":doc(&an).to_string()}));
	check["content"] = json!(interim);
	if let Some(delivery) = via_queue_delivery {
		receiver_responses.lock().unwrap().extend([
			call(
				"capability_describe",
				json!({"alias":"queue_delivery_read"}),
			),
			call("queue_delivery_read", json!({"delivery_ref":delivery})),
			call(
				"queue_delivery_decide",
				json!({"delivery_ref":delivery,"expected_version":0,"decision":"accept"}),
			),
		]);
	}
	receiver_responses.lock().unwrap().extend([
		check,
		call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Which currency applies?"}),
		),
	]);
	let worker = Harness {
		federation: b.clone(),
	};
	let mut asked = false;
	for _ in 0..50 {
		let run = aidash_server::database::test_root(async |outside| {
			b.store.run(outside, &TEST_FIXTURE, run_id).await
		})
		.await
		.unwrap();
		// The run is created waiting for its admission; only a wait after the
		// receiving Conductor has taken a model step is the question wait.
		if run.phase() == RunPhase::Waiting && !receiver_requests.lock().unwrap().is_empty() {
			asked = true;
			break;
		}
		assert!(worker.worker_once().await.unwrap(), "{:?}", run.state);
	}
	assert!(asked);
	let published: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
		"SELECT thread_id, run_id, idempotency_key FROM messages WHERE content = $1",
	)
	.bind(interim)
	.fetch_all(b.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(published.len(), 1, "{published:?}");
	assert_eq!(published[0].0.to_string(), thread);
	assert_eq!(published[0].1, run_id);
	assert!(
		published[0].2.starts_with(&format!("{run_id}:")) && published[0].2.ends_with(":output")
	);
	let leaked: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE content = $1")
		.bind(interim)
		.fetch_one(a.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(leaked, 0, "interim text is private to the receiving Card");
	let (status, history) = common::get(&aa, &scenario.token, &history_path).await;
	assert_eq!(status, 200, "{history}");
	let frames = history["events"].as_array().unwrap();
	assert!(
		frames
			.iter()
			.filter_map(|event| event["snapshot"]["participants"].as_array())
			.flatten()
			.any(|seat| {
				seat["id"] == "auditor"
					&& seat["state"] == "awake"
					&& seat["result"].is_null()
					&& seat.get("current_work").is_none()
			}),
		"{history}"
	);
	let (saw_cycle, requests) = {
		let captured = receiver_requests.lock().unwrap();
		(
			captured
				.iter()
				.any(|r| r["messages"].to_string().contains("node_cycle")),
			captured
				.iter()
				.map(|r| r["messages"].to_string())
				.collect::<Vec<_>>()
				.join("\n===\n"),
		)
	};
	assert!(
		saw_cycle,
		"the receiving Conductor did not see the node_cycle refusal; requests: {requests}"
	);
	// Both Deployments call their Tenant "acme". They are separate authorities.
	let notice = if by_member {
		"Audit the twelve receipts."
	} else if via_queue {
		"Verified all receipt amounts."
	} else {
		"Check the twelve receipts."
	};
	{
		let first = &receiver_requests.lock().unwrap()[0].clone();
		let context = common::captured_context(first);
		let snapshot = &context["snapshot"];
		assert_eq!(snapshot["task"]["goal"], goal);
		assert!(!snapshot["task"].to_string().contains(notice));
		assert!(
			snapshot["node_notice"]["description"]
				.as_str()
				.unwrap()
				.contains(notice)
		);
		assert!(
			first["messages"][0]["content"]
				.to_string()
				.contains("task.goal")
		);
		let first_tools: std::collections::BTreeMap<&str, &Value> = first["tools"]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|tool| {
				tool["function"]["name"]
					.as_str()
					.map(|name| (name, &tool["function"]))
			})
			.collect();
		for operation in conductor::TEAM_TOOLS {
			assert!(first_tools.contains_key(operation), "{first_tools:?}");
		}
		for operation in ["goal_propose", "task_plan_apply", "request_reply"] {
			assert!(!first_tools.contains_key(operation), "{first_tools:?}");
		}
		assert_eq!(
			first_tools.contains_key("queue_delivery_read"),
			via_queue,
			"remote Conductor delivery tool exposure parity: {first_tools:?}"
		);
		assert_eq!(
			first_tools.contains_key("queue_delivery_decide"),
			via_queue,
			"remote Conductor delivery tool exposure parity: {first_tools:?}"
		);
		if via_queue {
			let run_after =
				test_root(async |outside| b.store.run(outside, &TEST_FIXTURE, run_id).await)
					.await
					.unwrap();
			let durable = serde_json::to_value(&run_after.context).unwrap();
			let history = durable["history"].as_array().unwrap();
			let receipt_for = |tool_name: &str| {
				history
					.iter()
					.map(|entry| entry.get("event").unwrap_or(entry))
					.find(|event| event["kind"] == "tool" && event["call"]["name"] == tool_name)
					.map(|event| common::tool_receipt(&event["result"]))
					.unwrap_or_else(|| panic!("missing receipt for {tool_name}: {history:?}"))
			};
			assert_eq!(run_after.agent_version, conductor::VERSION);
			let described = receipt_for("capability_describe");
			assert_eq!(described["alias"], "queue_delivery_read", "{described}");
			assert_eq!(
				described["detail"]["parameters"], first_tools["queue_delivery_read"]["parameters"],
				"the described schema is the one the Conductor was given"
			);

			let builtins = aidash_application::tools::builtins();
			for name in ["queue_delivery_read", "queue_delivery_decide"] {
				let expected = aidash_application::tools::narrow_team_specification(
					builtins[name].specification(),
					None,
				);
				assert_eq!(
					first_tools[name]["parameters"], expected.parameters,
					"{name}"
				);
			}
			let read = receipt_for("queue_delivery_read");
			assert!(read.get("error").is_none(), "{read}");
			let decided = receipt_for("queue_delivery_decide");
			assert!(decided.get("error").is_none(), "{decided}");
		}
	}
	let inputs =
		test_root(async |outside| a.store.run_inputs(outside, &TEST_FIXTURE, asker_id).await)
			.await
			.unwrap();
	let question = inputs
		.iter()
		.find(|i| {
			i.idempotency_key
				.starts_with(aidash_domain::run_input::NODE_QUESTION_PREFIX)
		})
		.expect("question in the asking Participant's inbox");
	assert!(question.is_data);
	let note = conductor_requests::quoted_fields(&question.content, "node_question").unwrap();
	assert!(question.content.contains("> Which currency applies?"));
	assert_eq!(note["question"]["task"], json!(child));
	let reply_tool = if by_member {
		"work_return"
	} else {
		"work_handoff"
	};
	assert!(
		question
			.content
			.contains(&format!("{reply_tool} answers it"))
	);
	let reply = if by_member {
		call(
			"work_return",
			json!({"content":"Use yen.","question":note["question"]}),
		)
	} else {
		// The Node question can reach the Conductor as a message reference.
		// Read its original record before answering with the question token.
		let id = question
			.message_id
			.expect("Node question has a Thread record");
		scenario
			.responses
			.lock()
			.unwrap()
			.push_back(call("thread_read", json!({"kind":"message","id":id})));
		call(
			"work_handoff",
			json!({"instruction":"Use yen.","question":note["question"]}),
		)
	};
	scenario.responses.lock().unwrap().push_back(reply);
	let asker = Harness {
		federation: a.clone(),
	};
	let request: Uuid = serde_json::from_value(note["question"]["request"].clone()).unwrap();
	let mut answered = false;
	for _ in 0..20 {
		let journal: Value = sqlx::query_scalar(
			"SELECT human_requests FROM authorization_remote_execution WHERE task_id=$1",
		)
		.bind(child)
		.fetch_one(a.store.pool.fixture_driver())
		.await
		.unwrap();
		if journal.as_array().unwrap().iter().any(|record| {
			record["request"]["id"] == json!(request)
				&& record["request"]["response"]["answer"] == "Use yen."
		}) {
			answered = true;
			break;
		}
		assert!(asker.worker_once().await.unwrap());
	}
	assert!(
		answered,
		"the asking Participant answered the receiving Conductor"
	);
	if by_member || via_queue {
		let expected = if by_member {
			let mut tx = begin_fixture_deployment(a.store.pool.fixture_driver())
				.await
				.unwrap();
			let committed = Query::select()
				.column("event")
				.from("subnode_journal_events")
				.and_where(Expr::col("card").eq(Expr::value(scenario.thread)))
				.to_string(PostgresQueryBuilder);
			let events: Vec<Value> = sqlx::query_scalar(&committed)
				.fetch_all(&mut *tx)
				.await
				.unwrap();
			tx.rollback().await.unwrap();
			let event = events
				.iter()
				.find(|event| event["change"]["node_question_answered"]["question"] == json!(child))
				.expect("the member's answer was committed on the sending Card");
			json!({"answer":"Use yen.", "causing_event":event["sequence"],
				"dedup_key":event["dedup_key"], "trace_id":event["trace_id"]})
		} else {
			// The Conductor answers the queue's Node question via work_handoff.
			json!({"answer":"Use yen."})
		};
		// Repeat the authenticated remote human_read at the receiving Node.
		// A fresh Home handle must return exactly the same committed metadata.
		for _ in 0..2 {
			let run = aidash_server::database::test_root(async |outside| {
				b.store.run(outside, &TEST_FIXTURE, run_id).await
			})
			.await
			.unwrap();
			let delivered = aidash_server::database::test_root(async |outside| {
				aidash_server::federation::Home::new(b.clone(), run)
					.human_request_by_id(outside, request)
					.await
			})
			.await
			.unwrap();
			assert_eq!(delivered.id, request);
			assert_eq!(delivered.response.as_ref(), Some(&expected));
		}
		// A person can add a child on the original Home without delivering it
		// as a Run Input to the private receiving Card (ADRs 0119 and 0221).
		receiver_responses.lock().unwrap().extend([
			say("All twelve receipts use yen."),
			say(r#"{"verdict":"met","reason":"All twelve receipts were checked."}"#),
		]);
		if hidden_home_child {
			// Read before the join: its two sides share one task, and the worker's
			// step holds that task's only root.
			let parent =
				test_root(async |outside| a.store.task(outside, &TEST_FIXTURE, child).await)
					.await
					.unwrap();
			let create = async {
				completion_fault.entered.notified().await;
				let (status, created) = common::post(
					&aa,
					&scenario.token,
					&format!("/api/threads/{}/tasks", parent.thread_id),
					json!({
						"parent_id": child,
						"title": "private-home-child-canary",
						"description": "Human review"
					}),
				)
				.await;
				assert_eq!(status, 200, "{created}");
				let id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();

				completion_fault.resume.notify_one();
				id
			};
			let advance = async {
				for _ in 0..35 {
					tick(&worker).await;
					if !completion_fault.sends.lock().unwrap().is_empty() {
						return;
					}
				}
				panic!("the receiving worker did not submit its answer");
			};
			let (hidden, ()) = tokio::time::timeout(std::time::Duration::from_secs(300), async {
				tokio::join!(create, advance)
			})
			.await
			.unwrap();

			let receiving_thread: Uuid = thread.parse().unwrap();
			let mut held = None;
			for _ in 0..35 {
				let running =
					test_root(async |outside| b.store.run(outside, &TEST_FIXTURE, run_id).await)
						.await
						.unwrap();
				// The original Home's child is still unresolved. Neither side
				// may publish a completed result or close its root prematurely.
				let parent =
					test_root(async |outside| a.store.task(outside, &TEST_FIXTURE, child).await)
						.await
						.unwrap();
				assert!(!parent.status.is_terminal(), "{parent:?}");
				let home = test_root(async |outside| {
					a.store
						.snapshot(outside, &TEST_FIXTURE, parent.thread_id)
						.await
				})
				.await
				.unwrap();
				assert!(home.messages.iter().all(|message| {
					message
						.completion
						.as_ref()
						.is_none_or(|completion| completion.task_id != child)
				}));
				assert_eq!(
					test_root(async |outside| a.store.task(outside, &TEST_FIXTURE, hidden).await)
						.await
						.unwrap()
						.status,
					aidash_domain::TaskStatus::Open,
				);
				let private = test_root(async |outside| {
					b.store
						.snapshot(outside, &TEST_FIXTURE, receiving_thread)
						.await
				})
				.await
				.unwrap();
				let root = private
					.tasks
					.iter()
					.find(|task| task.parent_id.is_none())
					.expect("receiving Card root");
				assert!(
					!root.status.is_terminal(),
					"receiver settled before Home: {root:?}"
				);
				assert!(
					private.messages.iter().all(|message| message
						.completion
						.as_ref()
						.is_none_or(|completion| completion.task_id != root.id)),
					"receiver published a completion before Home accepted it",
				);
				assert!(!running.phase().is_terminal(), "{:?}", running.causes);
				if let aidash_domain::RunState::Waiting(wait) = &running.state
					&& let aidash_domain::run_state::WaitingState::Human {
						request_id,
						answer_by: None,
						..
					} = wait.as_ref()
					&& *request_id != request
				{
					held = Some(*request_id);
					break;
				}
				tokio::time::timeout(std::time::Duration::from_secs(300), tick(&worker))
					.await
					.expect("the receiving worker must finish its federated step");
			}
			let intervention = held.expect("unresolved Home child must yield an intervention");
			let task =
				test_root(async |outside| a.store.task(outside, &TEST_FIXTURE, hidden).await)
					.await
					.unwrap();
			let (status, result) = common::post(
				&aa,
				&scenario.token,
				&format!("/api/tasks/{hidden}/abandon"),
				json!({"revision":task.revision,"reason":"Reviewed separately"}),
			)
			.await;
			assert_eq!(status, 200, "{result}");
			let grant = note["question"]["grant"].as_str().unwrap();
			// The review reaches the asking Participant like every question of the Node.
			// Another person cannot answer in its place.
			let (status, refused) = common::post(
				&aa,
				&scenario.token,
				&format!("/api/tasks/{child}/remote-grants/{grant}/human-requests/answer"),
				json!({"id":intervention,"response":{"answer":"Continue"}}),
			)
			.await;
			assert_eq!(status, 403, "{refused}");
			let mut token = note["question"].clone();
			token["request"] = json!(intervention);
			let asked = test_root(async |outside| {
				a.store.run_inputs(outside, &TEST_FIXTURE, asker_id).await
			})
			.await
			.unwrap()
			.into_iter()
			.filter_map(|input| conductor_requests::quoted_fields(&input.content, "node_question"))
			.any(|note| note["question"] == token);
			assert!(asked, "the review is in the asking Participant's inbox");
			scenario.responses.lock().unwrap().push_back(call(
				"work_return",
				json!({"content":"Continue","question":token}),
			));
			let mut continued = false;
			for _ in 0..20 {
				let journal: Value = sqlx::query_scalar(
					"SELECT human_requests FROM authorization_remote_execution WHERE task_id=$1",
				)
				.bind(child)
				.fetch_one(a.store.pool.fixture_driver())
				.await
				.unwrap();
				continued = journal.as_array().unwrap().iter().any(|record| {
					record["request"]["id"] == json!(intervention)
						&& record["request"]["response"]["answer"] == "Continue"
				});
				if continued {
					break;
				}
				assert!(asker.worker_once().await.unwrap());
			}
			assert!(continued, "the asking Participant answered the review");
			if expire_grant {
				// The admission is already active. Home can accept the answer,
				// but cannot describe the grant once that answer ends the Task.
				// orm-query-exception: change only the admission deadline under the fixture deployment scope.
				let update = Query::update()
					.table(Alias::new("authorization_remote_grants"))
					.value_expr(
						Alias::new("expires_at"),
						Expr::value(Utc::now() - Span::days(1)),
					)
					.and_where(Expr::col("id").eq(Expr::value(Uuid::parse_str(grant).unwrap())))
					.to_string(PostgresQueryBuilder);
				let mut tx = a.store.pool.begin(&TEST_FIXTURE).await.unwrap();
				let expired = aidash_server::database::native::query(&update)
					.execute(&mut *tx)
					.await
					.unwrap();
				tx.commit().await.unwrap();
				assert_eq!(expired.rows_affected(), 1);
			}
			let before = receiver_requests.lock().unwrap().len();
			receiver_responses.lock().unwrap().extend([
				say("All twelve receipts use yen."),
				say(r#"{"verdict":"met","reason":"All twelve receipts were checked."}"#),
			]);
			let mut observed_pending = false;
			for _ in 0..35 {
				let run =
					test_root(async |outside| b.store.run(outside, &TEST_FIXTURE, run_id).await)
						.await
						.unwrap();
				if !observed_pending
					&& completion_fault
						.lost
						.load(std::sync::atomic::Ordering::Acquire)
				{
					// A terminal Home is not evidence that its private counterpart committed.
					assert_eq!(
						test_root(async |outside| a
							.store
							.task(outside, &TEST_FIXTURE, child)
							.await)
						.await
						.unwrap()
						.status,
						aidash_domain::TaskStatus::Completed
					);
					assert!(!run.phase().is_terminal());
					assert!(run.state.ending_tool().unwrap().finalizing);
					assert!(run.context.final_settlement.is_some());
					let private = test_root(async |outside| {
						b.store
							.snapshot(outside, &TEST_FIXTURE, receiving_thread)
							.await
					})
					.await
					.unwrap();
					let root = private
						.tasks
						.iter()
						.find(|task| task.parent_id.is_none())
						.unwrap();
					assert!(!root.status.is_terminal());
					assert!(private.messages.iter().all(|message| {
						message
							.completion
							.as_ref()
							.is_none_or(|end| end.task_id != root.id)
					}));
					observed_pending = true;
				}
				if run.phase().is_terminal() {
					break;
				}
				if run.control == aidash_domain::RunControl::Paused {
					let (status, result) = common::post(
						&aa,
						&scenario.token,
						&format!("/api/tasks/{child}/remote-grants/{grant}/control"),
						json!({"action":"resume"}),
					)
					.await;
					assert_eq!(status, 200, "{result}");
				}
				tick(&worker).await;
			}
			let run = test_root(async |outside| b.store.run(outside, &TEST_FIXTURE, run_id).await)
				.await
				.unwrap();
			assert_eq!(run.phase(), RunPhase::Completed, "{:?}", run.causes);
			assert!(observed_pending, "the committed Home reply was not lost");
			let key = run.completion_key();
			{
				let sends = completion_fault.sends.lock().unwrap();
				assert!(
					sends.len() >= 3,
					"the committed Home receipt must be replayed"
				);
				// The Home committed nothing for the refused end, so the reviewed answer
				// ends the same attempt: only a resume starts another one.
				assert_eq!(sends[0]["key"], json!(key));
				assert_eq!(sends[1]["key"], json!(key));
				assert!(sends[2..].iter().all(|retry| retry == &sends[1]));
			}
			assert!(
				receiver_requests.lock().unwrap().len() <= before + 2,
				"lost reply repeated inference"
			);
			assert!(receiver_requests.lock().unwrap().iter().all(|body| {
				let text = body.to_string();
				!text.contains("private-home-child-canary") && !text.contains(&hidden.to_string())
			}));
			let parent =
				test_root(async |outside| a.store.task(outside, &TEST_FIXTURE, child).await)
					.await
					.unwrap();
			let home = test_root(async |outside| {
				a.store
					.snapshot(outside, &TEST_FIXTURE, parent.thread_id)
					.await
			})
			.await
			.unwrap();
			let private = test_root(async |outside| {
				b.store
					.snapshot(outside, &TEST_FIXTURE, receiving_thread)
					.await
			})
			.await
			.unwrap();
			let root = private
				.tasks
				.iter()
				.find(|task| task.parent_id.is_none())
				.unwrap();
			let scoped = format!("scoped:{grant}:run_message_complete:{key}");
			for (task, snapshot, expected_key) in [
				(&parent, &home, scoped.as_str()),
				(root, &private, key.as_str()),
			] {
				assert_eq!(task.status, aidash_domain::TaskStatus::Completed);
				let messages: Vec<_> = snapshot
					.messages
					.iter()
					.filter(|message| {
						message
							.completion
							.as_ref()
							.is_some_and(|end| end.task_id == task.id)
					})
					.collect();
				assert_eq!(messages.len(), 1);
				assert_eq!(messages[0].idempotency_key.as_deref(), Some(expected_key));
				assert!(messages[0].content.contains("All twelve receipts use yen."));
			}
		}
		let mut returned = false;
		for _ in 0..35 {
			let inbox = test_root(async |outside| {
				a.store.run_inputs(outside, &TEST_FIXTURE, asker_id).await
			})
			.await
			.unwrap();
			if inbox.iter().any(|i| {
				i.is_data
					&& i.content.contains("All twelve receipts use yen.")
					&& i.idempotency_key.starts_with("team-notice:node-result:")
			}) {
				returned = true;
				break;
			}
			let receiving = aidash_server::database::test_root(async |outside| {
				b.store.run(outside, &TEST_FIXTURE, run_id).await
			})
			.await
			.unwrap();
			assert!(
				!receiving.phase().is_terminal(),
				"the asking member receives the Node's final result: {:?}, {:?}, inbox {inbox:?}",
				receiving.phase(),
				receiving.causes,
			);
			// Completion can make several sequential peer requests in one step.
			// Other coverage tests can keep the runner busy during those requests,
			// so allow a slow hosted runner to finish the whole step.
			tokio::time::timeout(std::time::Duration::from_secs(300), tick(&worker))
				.await
				.expect("the receiving worker must finish its federated step");
		}
		let last = test_root(async |outside| b.store.run(outside, &TEST_FIXTURE, run_id).await)
			.await
			.unwrap();
		assert!(
			returned,
			"the asking member receives the Node's final result: {:?}, {:?}, retry {:?}",
			last.phase(),
			last.causes,
			last.state,
		);
		assert!(
			receiver_requests.lock().unwrap().iter().any(|request| {
				let context = common::captured_context(request);
				let snapshot = &context["snapshot"];
				snapshot["task"]["goal"] == goal
					&& snapshot["node_replies"][0]["response"] == expected
			}),
			"the sender's reply must reach the receiver as evidence"
		);
		if via_queue {
			let received = aidash_server::database::test_root(async |outside| {
				b.store.runs(outside, &TEST_FIXTURE).await
			})
			.await
			.unwrap();
			assert_eq!(
				received
					.iter()
					.filter(|r| r.agent_id == conductor::ID)
					.count(),
				1
			);
			let inputs = test_root(async |outside| {
				a.store
					.run_inputs(outside, &TEST_FIXTURE, scenario.run)
					.await
			})
			.await
			.unwrap();
			assert_eq!(
				inputs
					.iter()
					.filter(|input| input
						.idempotency_key
						.starts_with("team-notice:node-result:")
						&& input.content.contains("All twelve receipts use yen."))
					.count(),
				1
			);
		}
		let (status, history) = common::get(&aa, &scenario.token, &history_path).await;
		assert_eq!(status, 200, "{history}");
		let frames = history["events"].as_array().unwrap();
		let results = frames
			.iter()
			.filter_map(|event| event["snapshot"]["participants"].as_array())
			.flatten()
			.filter(|seat| seat["id"] == "auditor");
		assert!(
			results
				.clone()
				.any(|seat| seat["state"] == "awake" && seat["result"].is_null())
		);
		assert!(
			results.clone().any(|seat| {
				seat["state"] == "asleep"
					&& seat["result"] == "All twelve receipts use yen."
					&& seat.get("current_work").is_none()
			}),
			"{history}"
		);
		let (status, board) =
			common::get(&ba, &bt, &format!("/api/nodes/{}/kanban", bn.node)).await;
		assert_eq!(status, 200, "{board}");
		let private_card = board["ended"]["cards"]
			.as_array()
			.unwrap()
			.iter()
			.find(|card| card["thread_id"] == thread)
			.expect("receiving Node's Card closed");
		assert_eq!(private_card["ending"], "completed");
	}
}

#[rstest::rstest]
#[tokio::test]
async fn the_addressed_reader_can_answer_on_the_card_without_control_of_the_workers_run(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (runtime, _, _) = fixture.runtime.parts();
	let mut team = document();
	team["participants"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"reviewer","person":"bob","why":"Bob can confirm the total."}));
	team["threads"] = json!([{"id":"review","participants":["worker","reviewer"],"writers":["worker","reviewer"],"ask":[],"pass":[],"why":"Confirm the total."}]);
	let scenario = Scenario::open_on(
		runtime,
		fixture.application.clone(),
		false,
		true,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the total."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"work_handoff",
				json!({"instruction":"Ask the reviewer to confirm the total."}),
			),
			call(
				"human_request",
				json!({"participant":"reviewer","kind":"QUESTION","prompt":"Is the total twelve?"}),
			),
		],
		Start::Design,
	)
	.await;
	scenario.advance_until(|r| r.recovery.team_wait).await;
	let bob = common::issued_credential(&scenario.runtime.store, "acme", "bob").await;
	let token = bob["token"].as_str().unwrap();
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let mut pending = None;
	let mut idle = 0;
	for _ in 0..80 {
		let (status, page) = common::get(&scenario.app, token, "/api/human-requests").await;
		assert_eq!(status, 200, "{page}");
		if let Some(req) = page["items"]
			.as_array()
			.unwrap()
			.iter()
			.find(|req| req["prompt"] == "Is the total twelve?")
		{
			pending = Some(req.clone());
			break;
		}
		if worker.worker_once().await.unwrap() {
			idle = 0;
			continue;
		}
		// A member woken by its team notice may still be inside the scheduler's
		// coalescing window, as `tick` allows for.
		idle += 1;
		if idle < 25 {
			tokio::time::sleep(std::time::Duration::from_millis(200)).await;
			continue;
		}
		{
			let runs = aidash_server::database::test_root(async |outside| {
				scenario.runtime.store.runs(outside, &TEST_FIXTURE).await
			})
			.await
			.unwrap();
			let last: Vec<_> = runs
				.iter()
				.map(|run| {
					let tool = run.context.events().rev().find_map(|event| match event {
						aidash_domain::context::ContextEvent::Tool { call, result, .. } => {
							Some((call.name.clone(), result.clone()))
						}
						_ => None,
					});
					let state: String = format!("{:?}", run.state).chars().take(400).collect();
					(
						run.agent_id.clone(),
						run.phase(),
						run.control,
						tool,
						state,
						run.recovery.team_wait,
					)
				})
				.collect();
			let mut inputs = Vec::new();
			for run in &runs {
				let keys: Vec<_> = test_root(async |outside| {
					scenario
						.runtime
						.store
						.run_inputs(outside, &TEST_FIXTURE, run.id)
						.await
				})
				.await
				.unwrap()
				.into_iter()
				.map(|input| (input.seq, input.idempotency_key))
				.collect();
				inputs.push((run.agent_id.clone(), run.observed_input_seq, keys));
			}
			panic!(
				"no Run could step before the question reached the reviewer: {last:?} inputs {inputs:?}"
			);
		}
	}
	let req = pending.expect("the reviewer's inbox contains the worker's question");
	assert_eq!(req["thread_id"], json!(scenario.thread));
	assert_ne!(req["run_id"], json!(scenario.run));
	let node = NodeAddress::derived(scenario.runtime.config.deployment.as_str(), "acme");
	for (person, expected) in [(token, true), (scenario.token.as_str(), false)] {
		let (status, board) = common::get(
			&scenario.app,
			person,
			&format!("/api/nodes/{}/kanban", node.node),
		)
		.await;
		assert_eq!(status, 200, "{board}");
		assert_eq!(
			board["your_turn"]["cards"]
				.as_array()
				.unwrap()
				.iter()
				.any(|c| c["thread_id"] == json!(scenario.thread)),
			expected
		);
	}
	let path = format!("/api/human-requests/{}/answer", req["id"].as_str().unwrap());
	let (status, denied) = common::post(
		&scenario.app,
		&scenario.token,
		&path,
		json!({"answer":"No"}),
	)
	.await;
	assert_eq!(status, 403, "{denied}");
	let (status, answer) = common::post(&scenario.app, token, &path, json!({"answer":"Yes"})).await;
	assert_eq!(status, 200, "{answer}");
	assert_eq!(answer["answered_by"], "bob");
}

#[rstest::rstest]
#[tokio::test]
async fn a_saved_parallel_team_receives_the_same_request_and_goal_at_both_entry_points(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut doc = document();
	let mut second = doc["participants"][0].clone();
	second["id"] = json!("reviewer");
	doc["participants"].as_array_mut().unwrap().push(second);
	doc["entry_points"] = json!(["worker", "reviewer"]);
	doc["exit_points"] = doc["entry_points"].clone();
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![call(
			"goal_propose",
			json!({"goal":"Identify every inconsistency."}),
		)],
		Start::Requester(doc),
	)
	.await;
	let waiting = scenario.advance_until(|run| run.recovery.team_wait).await;
	assert_eq!(scenario.attempts().await, 1);
	assert_eq!(waiting.recovery.team_tasks.len(), 2);
	let members = aidash_server::database::test_root(async |outside| {
		scenario.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	let mut copies = Vec::new();
	for id in &waiting.recovery.team_tasks {
		let member = members.iter().find(|run| run.task_id == *id).unwrap();
		let inputs = test_root(async |outside| {
			scenario
				.runtime
				.store
				.run_inputs(outside, &TEST_FIXTURE, member.id)
				.await
		})
		.await
		.unwrap();
		let handoffs: Vec<_> = inputs
			.iter()
			.filter(|input| input.idempotency_key.starts_with("team-notice:"))
			.collect();
		assert_eq!(handoffs.len(), 1);
		copies.push(handoffs[0].content.clone());
	}
	assert_eq!(copies[0], copies[1]);
	assert!(copies[0].contains("Check the report."));
	assert!(copies[0].contains("Identify every inconsistency."));
}

/// A requester's message in a Conducted Thread reaches the Conductor while it
/// waits on its team, instead of waiting out the team wait (#1406).
#[rstest::rstest]
#[tokio::test]
async fn a_requester_message_reaches_and_wakes_a_conductor_waiting_on_its_team(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// Two entry points, so the Conductor waits on its team rather than on a
	// single handoff.
	let mut doc = document();
	let mut second = doc["participants"][0].clone();
	second["id"] = json!("reviewer");
	doc["participants"].as_array_mut().unwrap().push(second);
	doc["entry_points"] = json!(["worker", "reviewer"]);
	doc["exit_points"] = doc["entry_points"].clone();
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![call(
			"goal_propose",
			json!({"goal":"Identify every inconsistency."}),
		)],
		Start::Requester(doc),
	)
	.await;
	scenario.advance_until(|run| run.recovery.team_wait).await;
	let wake = scenario.runtime.notify.notified();
	tokio::pin!(wake);
	wake.as_mut().enable();

	let (status, posted) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/channel-messages", scenario.thread),
		json!({"content":"Also check the appendix.","idempotency_key":Uuid::new_v4()}),
	)
	.await;

	assert_eq!(status, 200, "{posted}");
	let message: Uuid = serde_json::from_value(posted["message"]["id"].clone()).unwrap();
	let inputs = test_root(async |outside| {
		scenario
			.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	let delivered = inputs
		.iter()
		.find(|input| input.message_id == Some(message))
		.expect("the message is an input of the waiting Conductor Run");
	assert_eq!(
		delivered.idempotency_key,
		format!(
			"{}{message}",
			aidash_domain::run_input::CHANNEL_MESSAGE_PREFIX
		)
	);
	assert_eq!(delivered.content, "Also check the appendix.");
	tokio::time::timeout(std::time::Duration::from_secs(10), &mut wake)
		.await
		.expect("the post wakes waiting Runs");
}

#[rstest::rstest]
#[tokio::test]
async fn saved_team_runs_without_a_design_turn_and_saves_a_one_task_playbook_draft(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let doc = document();
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![call(
			"goal_propose",
			json!({"goal":"Identify every inconsistency."}),
		)],
		Start::Requester(doc.clone()),
	)
	.await;
	assert!(scenario.card().await["topology"].is_null());
	let run = scenario.advance_until(|r| r.recovery.team_wait).await;
	let card = scenario.card().await;
	assert_eq!(
		card["participants"][0]["current_work"]["id"],
		json!(run.recovery.team_tasks[0])
	);
	assert_eq!(scenario.attempts().await, 1);
	assert!(
		scenario.requests.lock().unwrap()[0]["messages"]
			.to_string()
			.contains("report-team")
	);

	assert_eq!(card["topology"]["document"], doc);
	let draft_input = json!({"revision":1,"name":"Review copy","description":"Inspect reports."});
	let (status, missing) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/drafts", Uuid::new_v4()),
		draft_input.clone(),
	)
	.await;
	assert_eq!(status, 404, "{missing}");
	let (status, draft) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/drafts", scenario.thread),
		draft_input,
	)
	.await;
	assert_eq!(status, 200, "{draft}");
	assert_eq!(draft["kind"], "playbook");
	let saved = &draft["config"]["tasks"][0];
	assert_eq!(saved["deliverable"], "Inspect reports.");
	assert_ne!(saved["completion_criteria"], doc["why_entry_exit"]);
	let seats = saved["topology"]["participants"].as_array().unwrap();
	for (seat, original) in seats.iter().zip(doc["participants"].as_array().unwrap()) {
		assert_ne!(seat["why"], original["why"]);
		if let Some(agent) = original["agent"].as_str() {
			assert_eq!(seat["ref"], agent.split('@').next().unwrap());
		}
	}
	let (status, hidden) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/registry/{}/1.0.0", draft["id"].as_str().unwrap()),
	)
	.await;
	assert_eq!(status, 403, "{hidden}");
}

#[rstest::rstest]
#[tokio::test]
async fn settings_open_the_configurators_fixed_team_only_for_a_mapped_administrator(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"List the settings for this Tenant."}),
			),
			call("tenant_overview", json!({})),
		],
		Start::Configurator,
	)
	.await;
	let team = scenario.card().await;
	let doc = &team["topology"]["document"];
	let configurator = format!(
		"{}@{}",
		aidash_application::registry::system::configurator::ID,
		aidash_application::registry::system::configurator::VERSION
	);
	assert_eq!(doc["participants"].as_array().unwrap().len(), 1);
	assert_eq!(doc["participants"][0]["agent"], configurator);
	assert_eq!(doc["entry_points"], doc["exit_points"]);
	assert_eq!(doc["entry_points"][0], doc["participants"][0]["id"]);
	assert!(team["participants"][0]["current_work"].is_null());
	let root = scenario.advance_until(|run| run.recovery.team_wait).await;
	let task = root.recovery.team_tasks[0];
	let member = aidash_server::database::test_root(async |outside| {
		scenario.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == task)
	.unwrap();
	assert_eq!(
		member.agent_id,
		aidash_application::registry::system::configurator::ID
	);
	scenario.run = member.id;
	use aidash_domain::context::ContextEvent;
	let checked = scenario
		.advance_until(|run| {
			run.context.events().any(
				|event| matches!(event, ContextEvent::Tool { call, .. } if call.name=="tenant_overview"),
			)
		})
		.await;
	let overview = checked
		.context
		.events()
		.find_map(|event| match event {
			ContextEvent::Tool { call, result, .. } if call.name == "tenant_overview" => {
				Some(aidash_domain::agent_result::payload(result))
			}
			_ => None,
		})
		.unwrap();
	let node = NodeAddress::derived(scenario.runtime.config.deployment.as_str(), "acme");
	assert!(
		overview["nodes"]
			.as_array()
			.unwrap_or_else(|| panic!("missing Nodes in the Configurator overview: {overview}"))
			.iter()
			.any(|entry| entry["name"] == json!(node.node)),
		"{overview}"
	);
}

#[rstest::rstest]
#[case::exact(Some("1.0.0"))]
#[case::omitted(None)]
#[tokio::test]
async fn conductor_can_choose_an_approved_search_result_when_it_writes_the_goal(
	#[case] version: Option<&str>,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut chosen = json!({"id":"report-team"});
	if let Some(version) = version {
		chosen["version"] = json!(version);
	}
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("playbook_search", json!({"query":"report"})),
			call(
				"goal_propose",
				json!({"goal":"Explain the report.","playbooks":[chosen]}),
			),
			call("topology_apply", json!({"document":document().to_string()})),
			call("work_handoff", json!({"instruction":"Explain the report."})),
		],
		Start::Conductor(document()),
	)
	.await;
	let run = scenario.advance_until(|r| r.recovery.team_wait).await;
	assert_eq!(scenario.attempts().await, 4);
	assert_eq!(
		scenario.card().await["participants"][0]["current_work"]["id"],
		json!(run.recovery.team_tasks[0])
	);
	let playbooks: Value = sqlx::query_scalar("SELECT playbooks FROM threads WHERE id = $1")
		.bind(scenario.thread)
		.fetch_one(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(playbooks["use"], "adapted", "a Conductor pick is adapted");
	assert_eq!(playbooks["items"][0]["id"], "report-team");
	assert_eq!(playbooks["items"][0]["version"], "1.0.0");
	let requests = scenario.requests.lock().unwrap();
	assert!(requests[1]["messages"].to_string().contains("report-team"));
}

#[rstest::rstest]
#[case::star(true)]
#[case::chain(false)]
#[tokio::test]
async fn three_participants_return_a_single_handoff(
	#[case] star: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let ids = ["lead", "writer", "reviewer"];
	let mut doc = document();
	let member = doc["participants"][0].clone();
	doc["participants"] = json!(ids.map(|id| {
		let mut p = member.clone();
		p["id"] = json!(id);
		p
	}));
	doc["entry_points"] = json!(["lead"]);
	doc["exit_points"] = json!([if star { "lead" } else { "reviewer" }]);
	doc["threads"]=json!((1..3).map(|i|{
        let a=if star {"lead"}else{ids[i-1]};let b=ids[i];
        let mut link=json!({"id":format!("to-{b}"),"participants":[a,b],"writers":[a,b],"ask":[],"pass":[],"why":"standard"});
        link[if star {"ask"}else{"pass"}]=json!([[a,b]]);
        link
    }).collect::<Vec<_>>());
	let mut script = vec![
		call("goal_propose", json!({"goal":"Check the report."})),
		call("topology_apply", json!({"document":doc.to_string()})),
		call("work_handoff", json!({"instruction":"Check the report."})),
	];
	if star {
		for to in &ids[1..] {
			script.push(call(
				"ask",
				json!({"thread":format!("to-{to}"),"to":to,"content":"Review your section."}),
			));
			script.push(call(
				"work_return",
				json!({"content":format!("Checked by {to}.")}),
			));
		}
	} else {
		script.push(call("pass", json!({"content":"The draft is ready."})));
		script.push(call("pass", json!({"content":"The edit is ready."})));
	}
	script.extend([
		call("work_return", json!({"content":"Both sections checked."})),
		say("Both sections checked."),
		say(r#"{"verdict":"met","reason":"Both checks completed."}"#),
	]);
	let scenario = Scenario::open(&fixture, false, script).await;
	scenario.advance_until(|r| r.recovery.team_wait).await;
	let count = scenario.attempts().await;
	let inference = scenario.inference_attempts().await;
	assert!(
		inference > 0,
		"the Conductor inferred before handing work over"
	);
	assert_eq!(
		scenario.card().await["participants"]
			.as_array()
			.unwrap()
			.len(),
		3
	);
	assert_eq!(
		scenario.card().await["thread_ids"]
			.as_object()
			.unwrap()
			.len(),
		2
	);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..120 {
		let run = aidash_server::database::test_root(async |outside| {
			scenario
				.runtime
				.store
				.run(outside, &TEST_FIXTURE, scenario.run)
				.await
		})
		.await
		.unwrap();
		if !run.recovery.team_wait {
			break;
		}
		assert_eq!(
			count,
			scenario.attempts().await,
			"Early Conductor inference"
		);
		assert_eq!(
			inference,
			scenario.inference_attempts().await,
			"The Conductor made no inference attempt between hand-over and return"
		);
		tick(&worker).await;
	}
	assert_eq!(
		inference,
		scenario.inference_attempts().await,
		"The Conductor made no inference attempt between hand-over and return"
	);
	scenario.until(RunPhase::Completed).await;
	assert!(scenario.responses.lock().unwrap().is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn a_request_in_a_named_space_keeps_its_team_threads_in_that_space(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut doc = document();
	let member = doc["participants"][0].clone();
	doc["participants"] = json!(["lead", "writer"].map(|id| {
		let mut p = member.clone();
		p["id"] = json!(id);
		p
	}));
	doc["entry_points"] = json!(["lead"]);
	doc["exit_points"] = json!(["lead"]);
	doc["threads"] = json!([{"id":"to-writer","participants":["lead","writer"],
		"writers":["lead","writer"],"ask":[["lead","writer"]],"pass":[],"why":"standard"}]);
	let script = vec![
		call("goal_propose", json!({"goal":"Check the report."})),
		call("topology_apply", json!({"document":doc.to_string()})),
		call("work_handoff", json!({"instruction":"Check the report."})),
	];
	let scenario = Scenario::open_in_named_space(&fixture, script).await;
	let space = json!(scenario.space.unwrap());
	scenario.advance_until(|r| r.recovery.team_wait).await;
	let links = scenario.card().await["thread_ids"].clone();
	let links = links.as_object().unwrap();
	assert_eq!(links.len(), 1, "{links:?}");
	for thread in std::iter::once(json!(scenario.thread)).chain(links.values().cloned()) {
		let (status, detail) = common::get(
			&scenario.app,
			&scenario.token,
			&format!("/api/threads/{}", thread.as_str().unwrap()),
		)
		.await;
		assert_eq!(status, 200, "{detail}");
		assert_eq!(detail["thread"]["scratch_space_id"], space, "{thread}");
	}
}

#[rstest::rstest]
#[tokio::test]
async fn graph_edit_is_a_request_and_history_starts_before_the_team(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	let base = format!("/api/threads/{}/topology", scenario.thread);
	let mut edit = json!({"expected_revision":1,"document":document(),"changes":[],"reason":"Use the reviewer.","summary":"Add review."});
	let path = format!("{base}/requests");
	assert_eq!(
		common::post(&scenario.app, &scenario.token, &path, edit.clone())
			.await
			.0,
		409
	);
	edit["expected_revision"] = json!(0);
	edit["reason"] = json!(" ");
	assert!(
		(400..500).contains(
			&common::post(&scenario.app, &scenario.token, &path, edit.clone())
				.await
				.0
		)
	);
	edit["reason"] = json!("Use the reviewer.");
	let (status, posted) = common::post(&scenario.app, &scenario.token, &path, edit).await;
	assert_eq!(status, 200, "{posted}");
	let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let rows:Vec<(Uuid,String,Option<Uuid>)>=sqlx::query_as("SELECT id, content, run_id FROM messages WHERE thread_id=$1 AND content LIKE 'The person edited the team%'")
        .bind(scenario.thread).fetch_all(&mut *tx).await.unwrap();
	assert_eq!(rows.len(), 1);
	assert_eq!(json!(rows[0].0), posted["message_id"]);
	assert!(rows[0].2.is_none());
	for expected in [
		"Revision they started from: 0",
		"What they changed:",
		"Add review.",
		"The structure they want:",
		"Their reason: Use the reviewer.",
		"What the editor's check found:",
	] {
		assert!(rows[0].1.contains(expected), "{expected}");
	}
	let inputs: i64 =
		sqlx::query_scalar("SELECT count(*) FROM run_inputs WHERE run_id=$1 AND message_id=$2")
			.bind(scenario.run)
			.bind(rows[0].0)
			.fetch_one(&mut *tx)
			.await
			.unwrap();
	assert_eq!(inputs, 1);
	tx.commit().await.unwrap();
	assert!(scenario.card().await["topology"].is_null());
	let (status, page) =
		common::get(&scenario.app, &scenario.token, &format!("{base}/history")).await;
	assert_eq!(status, 200, "{page}");
	assert!(page["initial"]["topology"].is_null());
	assert_eq!(
		page["events"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|m| m["kind"] == "topology_request")
			.count(),
		1
	);
	let (status, second) = common::post(
		&scenario.app,
		&scenario.token,
		&path,
		json!({
			"expected_revision":0,"document":document(),
			"changes":[{"path":"/entry_points","before":null,"after":["worker"]}],
			"reason":"One reviewer is enough.","summary":"Try one reviewer."
		}),
	)
	.await;
	assert_eq!(status, 200, "{second}");
	let mut ids = std::collections::BTreeSet::new();
	let mut cursor = None;
	let mut requests = 0;
	loop {
		let suffix = cursor.map_or(String::new(), |v| format!("&cursor={v}"));
		let (status, page) = common::get(
			&scenario.app,
			&scenario.token,
			&format!("{base}/history?limit=1{suffix}"),
		)
		.await;
		assert_eq!(status, 200);
		let marks = page["events"].as_array().unwrap();
		assert!(marks.len() <= 1);
		for mark in marks {
			assert!(ids.insert(mark["id"].as_str().unwrap().to_owned()));
			requests += usize::from(mark["kind"] == "topology_request");
		}
		let Some(next) = page["next_cursor"].as_str() else {
			break;
		};
		let next: i64 = next.parse().unwrap();
		assert!(next > cursor.unwrap_or(0));
		cursor = Some(next);
	}
	assert_eq!(requests, 2);
}

#[rstest::rstest]
#[case::exact_document(false)]
#[case::different_grants(true)]
#[tokio::test]
async fn requester_confirms_only_the_exact_graph_edit(
	#[case] alter: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let ext_entry = json!({
		"id":"claude-ext","version":"1.0.0","kind":"external_agent",
		"name":{"en":"Claude Ext"},"description":{"en":"ACP external agent"},
		"config":{"harness":"claude_code","model":"claude-sonnet-4-5","guidance":"Assist"}
	});
	let (status, reg) =
		common::post(&scenario.app, &scenario.token, "/api/registry", ext_entry).await;
	assert_eq!(status, 200, "{reg}");
	let (status, appr) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":node,"approvals":[{"entry":{"id":"claude-ext","version":"1.0.0"},"expected_revision":0,"enabled":true}]}),
	)
	.await;
	assert_eq!(status, 200, "{appr}");
	let mut doc = json!({
		"participants":[{"id":"worker","external_agent":"claude-ext@1.0.0","why":"standard"}],
		"threads":[],
		"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"standard"
	});
	let (status, posted) = common::post(&scenario.app, &scenario.token,
        &format!("/api/threads/{}/topology/requests", scenario.thread),
        json!({"expected_revision":0, "document":doc, "changes":[], "reason":"Use external agent.", "summary":"Use approved external agent."})).await;
	assert_eq!(status, 200, "{posted}");
	if alter {
		doc["participants"][0]["why"] = json!("Altered reason.");
	}
	scenario.responses.lock().unwrap().extend([
		call(
			"thread_read",
			json!({"kind":"message","id":posted["message_id"]}),
		),
		call("goal_propose", json!({"goal":"Check the report."})),
		call(
			"topology_apply",
			json!({"document":doc.to_string(),"revision":0,"request":posted["message_id"]}),
		),
		say("Applied the requested team."),
		say(r#"{"verdict":"met","reason":"The requested team was applied."}"#),
	]);
	let waiting = scenario
		.advance_until(|r| {
			common::awaited_tool_call(r).is_some() || r.phase() == RunPhase::Completed
		})
		.await;
	assert!(
		waiting.context.events().any(|event| matches!(
			event,
			aidash_domain::context::ContextEvent::Tool { call, result, .. }
				if call.name == "thread_read" && result.to_string().contains("Use external agent.")
		)),
		"The Conductor must be able to read the original request"
	);
	let awaited = common::awaited_tool_call(&waiting);
	assert_eq!(
		awaited.is_some(),
		alter,
		"{:?}",
		awaited.map(|(_, call)| (call.name, call.arguments))
	);
	let applied = waiting.context.events().find_map(|event| match event {
		aidash_domain::context::ContextEvent::Tool { call, result, .. }
			if call.name == "topology_apply" =>
		{
			Some(receipt(result))
		}
		_ => None,
	});
	// The exact document passes the request check and applies the lone External
	// Agent seat directly (ADR 0252 §1, #1414); an altered document is refused.
	if alter {
		assert!(scenario.card().await["topology"].is_null(), "{applied:?}");
	} else {
		assert!(
			applied
				.as_ref()
				.is_some_and(|r| r.get("revision").is_some()),
			"{applied:?}"
		);
	}
}

#[rstest::rstest]
#[case::delegated_ask("delegated ask")]
#[case::bounded_return("bounded return to entry")]
#[case::reciprocal_asks("reciprocal asks")]
#[case::board("board")]
#[case::independent_entries("independent entries")]
#[case::two_entries_join("two entries join")]
#[case::passed_ask("asked work passes before returning")]
#[case::fixed_back_pass("fixed Back Pass")]
#[case::ask_then_pass("ask then pass")]
#[tokio::test]
async fn written_thread_graph_returns_to_the_conductor(
	#[case] name: &str,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let cases: Vec<Value> = serde_json::from_str(include_str!(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/../crates/aidash-domain/src/topology/tests/runtime_cases.json"
	)))
	.unwrap();
	let case = cases.iter().find(|c| c["name"] == name).unwrap();
	let mut script = vec![
		call("goal_propose", json!({"goal":"Check the report."})),
		call(
			"topology_apply",
			json!({"document":case["document"].to_string()}),
		),
		call("work_handoff", json!({"instruction":"Check the report."})),
	];
	for step in case["steps"].as_array().unwrap() {
		let fields: Vec<_> = step.as_str().unwrap().split(':').collect();
		script.push(match fields.as_slice() {
			["ask", link, to] => call(
				"ask",
				json!({"thread":format!("link-{link}"),"to":to,"content":"Check this section."}),
			),
			["pass"] => call("pass", json!({"content":"Section checked."})),
			["return"] => call("work_return", json!({"content":"Results checked."})),
			_ => panic!("Unknown fixture step {step}"),
		});
	}
	script.extend([
		say("Results checked."),
		say(r#"{"verdict":"met","reason":"Results checked."}"#),
	]);
	let scenario = Scenario::open(&fixture, false, script).await;
	scenario.advance_until(|r| r.recovery.team_wait).await;
	let count = scenario.attempts().await;
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..200 {
		let run = aidash_server::database::test_root(async |outside| {
			scenario
				.runtime
				.store
				.run(outside, &TEST_FIXTURE, scenario.run)
				.await
		})
		.await
		.unwrap();
		if !run.recovery.team_wait {
			break;
		}
		assert_eq!(scenario.attempts().await, count);
		tick(&worker).await;
	}
	scenario.until(RunPhase::Completed).await;
	assert!(scenario.responses.lock().unwrap().is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn participant_request_wakes_conductor_but_busy_member_and_undeclared_pair_are_refused(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let cases: Vec<Value> = serde_json::from_str(include_str!(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/../crates/aidash-domain/src/topology/tests/runtime_cases.json"
	)))
	.unwrap();
	let doc = &cases.iter().find(|c| c["name"] == "delegated ask").unwrap()["document"];
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":doc.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
			call(
				"ask",
				json!({"thread":"link-ab","to":"c","content":"This pair is undeclared."}),
			),
			call(
				"topology_request",
				json!({"reason":"A single reviewer would suffice."}),
			),
		],
	)
	.await;
	scenario.advance_until(|r| r.recovery.team_wait).await;
	let before = scenario.attempts().await;
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let mut request = None;
	for _ in 0..60 {
		let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		request=sqlx::query_scalar::<_,Uuid>("SELECT (data->>'message_id')::uuid FROM events WHERE kind='topology.requested' AND thread_id IN (SELECT id FROM threads WHERE card_thread_id=$1)").bind(scenario.thread).fetch_optional(&mut *tx).await.unwrap();
		tx.commit().await.unwrap();
		if request.is_some() {
			break;
		}
		assert_eq!(scenario.attempts().await, before);
		tick(&worker).await;
	}
	let request = request.expect("Participant sent the Conductor its reason");
	let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let invalid_posts:i64=sqlx::query_scalar("SELECT count(*) FROM messages WHERE content=$1 AND thread_id IN (SELECT id FROM threads WHERE card_thread_id=$2)")
        .bind("This pair is undeclared.").bind(scenario.thread).fetch_one(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(invalid_posts, 0);
	// The hand-off still held by `a` is the unfinished work the removal must refuse.
	let mut replacement = document();
	replacement["why_entry_exit"] = json!("All checks would go to the new reviewer.");
	scenario.responses.lock().unwrap().extend([
		call(
			"topology_apply",
			json!({"document":replacement.to_string(),"revision":1,"request":request}),
		),
		call(
			"human_request",
			json!({"kind":"question","prompt":"The original Participant still holds work."}),
		),
	]);
	let refused = |request: &Value| {
		request["messages"].as_array().is_some_and(|messages| {
			messages.iter().any(|message| {
				let content = message_text_content(&message["content"]);
				message["role"] == "tool"
					&& content.contains("The new Topology omits holder")
					&& content.contains("of unfinished work.")
			})
		})
	};
	for _ in 0..200 {
		if scenario.requests.lock().unwrap().iter().any(refused) {
			break;
		}
		tick(&worker).await;
	}
	assert!(scenario.attempts().await > before);
	assert_eq!(scenario.card().await["topology"]["revision"], 1);
	assert!(
		scenario.requests.lock().unwrap().iter().any(refused),
		"conductor run {} has no refusal tool result",
		scenario.run
	);
}

#[rstest::rstest]
#[tokio::test]
async fn work_queue_executes_inline_items_and_reports_summary_on_card(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let doc = json!({
		"participants": [
			{"id": "worker", "agent": "research@1.0.0", "why": "Summarizes one chapter"},
			{"id":"boundary","agent":"research@1.0.0","why":"The independent queue can also be fed by the surrounding team."}
		],
		"threads": [
			{"id":"queue-exit","participants":["worker","boundary"],"writers":["worker","boundary"],"ask":[],"pass":[["worker","boundary"]],"why":"Queue exit to the surrounding team."},
			{"id":"queue-entry","participants":["worker","boundary"],"writers":["worker","boundary"],"ask":[],"pass":[["boundary","worker"]],"back":[{"pair":["boundary","worker"],"rounds":1}],"why":"Queue input from the surrounding team."}
		],
		"load_balancing": [{
			"queue": "chapters",
			"members":["worker"],
			"source": {
				"items": [
					{"item_id": "ch-1", "instruction": "Summarize chapter 1"},
					{"item_id": "ch-2", "instruction": "Summarize chapter 2"}
				]
			},
			"completion_criteria": "The chapter summary cites its sections",
			"why": "Process both chapters concurrently through one worker template"
		}],
		"entry_points": ["worker"],
		"exit_points": ["boundary"],
		"why_entry_exit": "The boundary returns the worker's chapter summaries to the Conductor."
	});
	let script = vec![
		call(
			"goal_propose",
			json!({"goal": "Summarize both chapters via a Work Queue."}),
		),
		call("topology_apply", json!({"document": doc.to_string()})),
		call(
			"work_handoff",
			json!({"instruction": "Summarize the assigned chapter."}),
		),
	];
	const READY: &str = "Ready to close the chapter queue?";
	let mut conductor = script.into_iter();
	let scenario = Scenario::open(&fixture, false, Vec::new()).await;
	// Match the chapter and the collector independently. Each item has its
	// own Goal judge, and either chapter may reach the boundary first.
	scenario.respond_with(move |request| {
		let messages = request["messages"].to_string();
		if messages.contains("You judge whether a task") {
			return Some(say(
				r#"{"verdict":"met","reason":"The assigned chapters were summarized."}"#,
			));
		}
		let tools = request["tools"].to_string();
		if run_message_catch_up(request) {
			return Some(say("Summarize both chapters and collect each result."));
		}
		if tools.contains("goal_propose") {
			// A return that arrives while the Conductor answers discards that
			// answer, so the question is asked until the history records it.
			return conductor.next().or_else(|| {
				Some(if messages.contains(READY) {
					say("Both chapters summarized.")
				} else {
					call("human_request", json!({"kind":"QUESTION","prompt":READY}))
				})
			});
		}
		if tools.contains("work_return") {
			// Two chapters that end together reach the boundary in one Run, and
			// one return then answers for both, so it names what it received.
			let collected: String = (1..=2)
				.filter(|chapter| messages.contains(&format!("Chapter {chapter} summary.")))
				.map(|chapter| format!("Collected chapter {chapter}. "))
				.collect();
			return Some(call("work_return", json!({"content":collected.trim_end()})));
		}
		for chapter in 1..=2 {
			if messages.contains(&format!("Item ID: ch-{chapter}")) {
				return Some(say(&format!("Chapter {chapter} summary.")));
			}
		}
		None
	});
	// A person may set the Work Queue's protective ceiling before the Conductor
	// applies the document that declares the queue (ADR 0193). The stored value
	// is what the scaler dispatches under.
	{
		let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		sqlx::query(
			"INSERT INTO thread_queue_limits (tenant, thread_id, queue, max_concurrency, why_limit, revision, updated_by, updated_at)
			 VALUES ('acme', $1, 'chapters', 2, 'Keep two chapters in flight at once', 1, 'alice', now())",
		)
		.bind(scenario.thread)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	// The Conductor applies the document and dispatches under the stored limit.
	scenario.advance_until(|run| run.recovery.team_wait).await;
	let card = scenario.card().await;
	assert_eq!(card["topology"]["revision"], 1);
	assert_eq!(
		card["queue_limits"],
		json!([{
			"queue": "chapters",
			"max_concurrency": 2,
			"why_limit": "Keep two chapters in flight at once",
			"revision": 1,
			"updated_by": "alice",
			"updated_at": card["queue_limits"][0]["updated_at"].clone(),
		}]),
		"{card}"
	);
	assert_eq!(
		card["work_queues"][0]["max_concurrency"], 2,
		"the runtime dispatches under the person's stored limit: {card}"
	);

	// A person changes the limit through the queue limit control, never through
	// the Topology document. A stale revision is refused.
	let path = format!("/api/threads/{}/queues/chapters/limit", scenario.thread);
	let (status, stale) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&path,
		json!({"expected_revision":0,"max_concurrency":3,"why_limit":"Protect the renderer quota"}),
	)
	.await;
	assert_eq!(status, 409, "{stale}");
	let (status, applied) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&path,
		json!({"expected_revision":1,"max_concurrency":3,"why_limit":"Protect the renderer quota"}),
	)
	.await;
	assert_eq!(status, 200, "{applied}");
	assert_eq!(applied["revision"], 2, "{applied}");
	assert_eq!(applied["limit"]["max_concurrency"], 3, "{applied}");
	assert_eq!(applied["limit"]["updated_by"], "alice", "{applied}");
	let card = scenario.card().await;
	assert_eq!(card["queue_limits"][0]["max_concurrency"], 3, "{card}");
	assert_eq!(
		card["work_queues"][0]["max_concurrency"], 3,
		"the runtime takes the person's limit from the next slot: {card}"
	);

	// Another person's credential may set the limit...
	let child = common::issued_credential(&scenario.runtime.store, "acme", "alice").await;
	let child_id: Uuid = serde_json::from_value(child["credential"]["id"].clone()).unwrap();
	let (status, raised) = common::request(
		&scenario.app,
		child["token"].as_str().unwrap(),
		"PUT",
		&path,
		json!({"expected_revision":2,"max_concurrency":4,"why_limit":"Protect the renderer quota"}),
	)
	.await;
	assert_eq!(status, 200, "{raised}");
	assert_eq!(raised["revision"], 3, "{raised}");

	// ...but a Run's child credential acts for an Agent, so it cannot.
	{
		let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		sqlx::query(
			"UPDATE authorization_credentials SET parent_id = (
				SELECT id FROM authorization_credentials WHERE tenant = 'acme' AND subject = 'alice'
				AND parent_id IS NULL ORDER BY created_at ASC LIMIT 1
			) WHERE id = $1::uuid",
		)
		.bind(child_id)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let (status, refused) = common::request(
		&scenario.app,
		child["token"].as_str().unwrap(),
		"PUT",
		&path,
		json!({"expected_revision":3,"max_concurrency":9,"why_limit":"A Run must not choose this"}),
	)
	.await;
	assert_eq!(status, 403, "{refused}");

	// Clearing the limit returns the queue to unbounded-but-scaled scaling.
	let (status, cleared) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&path,
		json!({"expected_revision":3}),
	)
	.await;
	assert_eq!(status, 200, "{cleared}");
	assert_eq!(cleared["revision"], 4, "{cleared}");
	assert!(cleared["limit"].is_null(), "{cleared}");
	let card = scenario.card().await;
	assert!(card["queue_limits"].is_null(), "{card}");
	assert!(
		card["work_queues"][0]["max_concurrency"].is_null(),
		"{card}"
	);

	assert_eq!(card["cleared_queue_revisions"]["chapters"], 4);
	let (status, restored) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&path,
		json!({"expected_revision":4,"max_concurrency":2,"why_limit":"Protect the renderer quota"}),
	)
	.await;
	assert_eq!(status, 200, "{restored}");
	assert_eq!(restored["revision"], 5);
	let (status, stale) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&path,
		json!({"expected_revision":1}),
	)
	.await;
	assert_eq!(status, 409, "{stale}");
	assert_eq!(
		scenario.card().await["queue_limits"][0]["max_concurrency"],
		2
	);
	let (status, cleared) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&path,
		json!({"expected_revision":5}),
	)
	.await;
	assert_eq!(status, 200, "{cleared}");

	// The first chapter can wake the Conductor before the second returns.
	// Keep the Card open until both chapters reach its input ledger.
	let chapters = ["Collected chapter 1.", "Collected chapter 2."];
	let waiting = scenario
		.advance_until(|run| {
			matches!(&run.state,
				aidash_domain::RunState::Waiting(wait) if wait.request_id().is_some()
			)
		})
		.await;
	let aidash_domain::RunState::Waiting(wait) = waiting.state else {
		unreachable!()
	};
	let request = wait.request_id().unwrap();
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..50 {
		let inputs = test_root(async |outside| {
			scenario
				.runtime
				.store
				.run_inputs(outside, &TEST_FIXTURE, scenario.run)
				.await
		})
		.await
		.unwrap();
		if chapters
			.iter()
			.all(|chapter| inputs.iter().any(|input| input.content.contains(chapter)))
		{
			break;
		}
		tick(&worker).await;
	}
	let inputs = test_root(async |outside| {
		scenario
			.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	for summary in chapters {
		assert!(
			inputs.iter().any(|input| input.content.contains(summary)),
			"{summary}"
		);
	}
	let (status, answer) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/human-requests/{request}/answer"),
		json!({"answer":"Both chapters are in. Finish."}),
	)
	.await;
	assert_eq!(status, 200, "{answer}");
	scenario.until(RunPhase::Completed).await;
	let card = scenario.card().await;
	let queues = card["work_queues"]
		.as_array()
		.expect("card must include work_queues summary");
	assert_eq!(queues.len(), 1, "{card}");
	let queue = &queues[0];
	assert_eq!(queue["queue"], "chapters");
	assert_eq!(queue["total"], 2, "{queue}");
	assert_eq!(queue["completed"], 2, "{queue}");
	assert_eq!(queue["failed"], 0, "{queue}");
	assert_eq!(queue["pending"], 0, "{queue}");
	assert_eq!(queue["running"], 0, "{queue}");
	assert!(queue["max_concurrency"].is_null(), "{queue}");
	assert_eq!(queue["circuit_broken"], false, "{queue}");
	let items = queue["items"].as_array().expect("queue items");
	assert_eq!(items.len(), 2, "{queue}");
	for expected_id in ["ch-1", "ch-2"] {
		let item = items
			.iter()
			.find(|entry| entry["item_id"] == expected_id)
			.unwrap_or_else(|| panic!("missing item {expected_id} in {queue}"));
		assert_eq!(item["status"], "completed", "{item}");
		// The Item Output Folder lies in the Item Task's Thread (#1846).
		let dir = item["output_dir"].as_str().unwrap();
		assert!(
			dir.starts_with("/work/threads/")
				&& dir.ends_with(&format!("/queues/chapters/{expected_id}/")),
			"{item}"
		);
		assert!(item["child_task_id"].is_string(), "{item}");
	}
}

#[rstest::rstest]
#[case::at_the_cap(3, 3, true)]
#[case::above_the_cap(3, 4, false)]
#[case::raised_cap(40, 33, true)]
#[tokio::test]
async fn ring_rounds_are_capped_by_the_tenants_person_set_limit(
	#[case] cap: u32,
	#[case] rounds: u64,
	#[case] accepted: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call(
				"topology_check",
				json!({"document":ring_team(rounds).to_string()}),
			),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Is the ring enough?"}),
			),
		],
	)
	.await;
	// The ceiling is a Tenant execution setting a person owns; the Conductor
	// never supplies it. Changing it changes what its check accepts.
	let admin = common::BrowserMapping::new(&scenario.runtime, "acme", "alice").await;
	let path = "/api/tenants/acme/execution-settings";
	let (status, initial) = admin.send("GET", path, Value::Null).await;
	assert_eq!(status, 200, "{initial}");
	assert_eq!(initial["topology_max_rounds"], 32, "{initial}");
	let (status, saved) = admin
		.send(
			"PUT",
			path,
			json!({
				"lease_recovery_limit":initial["lease_recovery_limit"],
				"expected_revision":initial["revision"],
				"topology_max_rounds":cap
			}),
		)
		.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(saved["topology_max_rounds"], cap, "{saved}");
	scenario.until(RunPhase::Waiting).await;
	let checked = scenario.requests.lock().unwrap()[1]["messages"].to_string();
	if accepted {
		// The tool result adds no Rounds violation. Its JSON quotes are escaped
		// inside the request message.
		assert!(checked.contains("violations"), "{checked}");
		assert!(!checked.contains("rounds_above_cap"), "{checked}");
	} else {
		assert!(
			checked.contains(&format!(
				"A person sets the maximum rounds; lower rounds to {cap} or ask them to raise the cap."
			)),
			"{checked}"
		);
	}
}

#[rstest::rstest]
#[case::widening_denied("deny")]
#[case::widening_approved("allow_once")]
#[case::narrowing("")]
#[tokio::test]
async fn a_threads_writers_widen_only_with_the_requesters_approval(
	#[case] decision: &str,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (first, changed) = if decision.is_empty() {
		// Removing the spoke removes its writing right on its Thread.
		(
			star_team(&["b", "c"], "Both spokes answer the hub."),
			star_team(&["b"], "The second spoke is no longer needed."),
		)
	} else {
		(
			board_team(&["a", "b", "c"], "Three reviewers share one room."),
			board_team(&["a", "b", "c", "d"], "A fourth reviewer joins the room."),
		)
	};
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the report."})),
			call("topology_apply", json!({"document":first.to_string()})),
			call(
				"work_handoff",
				json!({"instruction":"Review the report.","question":null}),
			),
			call(
				"topology_request",
				json!({"reason":"The room's writers should change."}),
			),
		],
	)
	.await;
	scenario.advance_until(|r| r.recovery.team_wait).await;
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let mut request = None;
	for _ in 0..120 {
		let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		request = sqlx::query_scalar::<_, Uuid>(
			"SELECT (data->>'message_id')::uuid FROM events WHERE kind='topology.requested' AND thread_id IN (SELECT id FROM threads WHERE card_thread_id=$1)",
		)
		.bind(scenario.thread)
		.fetch_optional(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		if request.is_some() {
			break;
		}
		tick(&worker).await;
	}
	let request = request.expect("the Participant sent the Conductor its reason");
	scenario.responses.lock().unwrap().extend([call(
		"topology_apply",
		json!({"document":changed.to_string(),"revision":1,"request":request}),
	)]);
	let mut awaited = None;
	for _ in 0..120 {
		// A change that applies moves the saved revision from 1 to 2.
		let card = scenario.card().await;
		if card["topology"]["revision"] == json!(2) {
			break;
		}
		let run = aidash_server::database::test_root(async |outside| {
			scenario
				.runtime
				.store
				.run(outside, &TEST_FIXTURE, scenario.run)
				.await
		})
		.await
		.unwrap();
		if let Some(approval) = common::awaited_tool_call(&run) {
			awaited = Some(approval);
			break;
		}
		tick(&worker).await;
	}
	let card = scenario.card().await;
	if decision.is_empty() {
		assert!(awaited.is_none(), "narrowing needs no approval: {card}");
		assert_eq!(card["topology"]["revision"], 2, "{card}");
		assert!(
			!card["topology"]["document"]["threads"]
				.to_string()
				.contains("link-ac"),
			"{card}"
		);
		return;
	}
	// Without the requester's decision the applied team does not change.
	let (approval, _) = awaited.expect("widening awaits the requester's approval");
	assert_eq!(card["topology"]["revision"], 1, "{card}");
	let (status, decided) =
		common::decide_tool_call(&scenario.app, &scenario.token, approval, decision).await;
	assert_eq!(status, 200, "{decided}");
	if decision == "deny" {
		for _ in 0..20 {
			tick(&worker).await;
		}
		let card = scenario.card().await;
		assert_eq!(card["topology"]["revision"], 1, "{card}");
		assert!(
			!card["topology"]["document"]["threads"]
				.to_string()
				.contains("\"d\""),
			"{card}"
		);
		return;
	}
	for _ in 0..120 {
		if scenario.card().await["topology"]["revision"] == json!(2) {
			break;
		}
		tick(&worker).await;
	}
	let card = scenario.card().await;
	assert_eq!(card["topology"]["revision"], 2, "{card}");
	assert!(
		card["topology"]["document"]["threads"]
			.to_string()
			.contains("\"d\""),
		"{card}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn the_host_commits_and_replays_only_the_next_executable_task_group(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::StepAuthority;

	enable_duty_webhooks(&fixture.application).await;
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Verify the balances from authoritative sources."}),
			),
			call("task_plan_read", json!({})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which edition will be published?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	assert_eq!(root.agent_version, aidash_domain::tool::conductor::VERSION);
	assert!(root.context.events().any(|event| matches!(
		event,
		aidash_domain::context::ContextEvent::Tool { call, result, .. }
			if call.name == "task_plan_read"
				&& aidash_domain::agent_result::payload(result)["plan"]["revision"] == 0
	)));
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let task = |id: &str, dependencies: Value| {
		json!({
			"id":id,"deliverable":format!("Accepted {id}"),"completion_criteria":"Cites the authoritative source.",
			"topology":document(),"dependencies":dependencies
		})
	};
	let append = |task| json!({"operation":"append","task":task});
	let source = append(task("ledger", json!([])));
	let verification = append(task(
		"verification",
		json!([{
			"producer":"ledger","result":"signed ledger","confirmed_by":"conductor",
			"version":Uuid::new_v4(),
		}]),
	));
	let invalid = json!({"revision":0,"operations":[source.clone(),verification]});
	let rejected = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":invalid.to_string()}),
			"blocked-plan-group",
		)
		.await
		.unwrap();
	assert_eq!(
		rejected["violations"][0]["code"], "task_result_unconfirmed",
		"{rejected}"
	);
	assert_eq!(
		scenario.card().await["task_plan"]["plan"]["entries"],
		json!({})
	);

	let interval = json!({"kind":"interval","every_seconds":3600});
	let research = json!({"id":"research","version":"1.0.0"});
	let (status, standing) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/duties", scenario.thread),
		json!({"title":"Archive receipt","mission":"Collect the unique receipt.",
			"agent":research,"trigger":interval}),
	)
	.await;
	assert_eq!(status, 200, "{standing}");
	let duty_id = standing["id"].as_str().unwrap();
	let mut intake = task("receipts", json!([]));
	intake["topology"]["duties"] = json!([{
		"kind":"standing","id":"archive","why":"It watches the archive.","duty":duty_id,
		"wait":{"condition":"Wait for the exact archive status.","matches":{"state":"published"}},
	}]);
	// A Duty nothing can send an event to would keep the plan open for good.
	let silent = json!({"revision":0,"operations":[append(intake.clone())]});
	let refused = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":silent.to_string()}),
			"silent-duty",
		)
		.await
		.unwrap();
	assert_eq!(
		refused["violations"][0]["code"], "standing_duty_unusable",
		"{refused}"
	);
	let (status, trigger) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/duties/{duty_id}/triggers"),
		json!({"kind":"webhook"}),
	)
	.await;
	assert_eq!(status, 200, "{trigger}");
	let current = json!({"revision":0,"operations":[source,append(intake.clone())]});
	let arguments = json!({"document":current.to_string()});
	let valid = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			arguments.clone(),
			"ready-plan-group",
		)
		.await
		.unwrap();
	assert_eq!(valid["violations"], json!([]), "{valid}");
	assert_eq!(valid["revision"], 1);
	assert_eq!(valid["team_tasks"].as_array().unwrap().len(), 2);
	assert_eq!(
		authority
			.task_plan_call(
				&scenario.runtime,
				&root,
				"task_plan_apply",
				arguments,
				"ready-plan-group",
			)
			.await
			.unwrap(),
		valid
	);
	let wait = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":"{\"revision\":1,\"operations\":[]}"}),
			"wait-for-existing",
		)
		.await
		.unwrap();
	assert_eq!(wait["revision"], 1);
	assert_eq!(wait["team_wait"], true);
	assert_eq!(wait["team_tasks"], valid["team_tasks"]);

	let card = scenario.card().await;
	for id in ["ledger", "receipts"] {
		assert_eq!(
			card["task_plan"]["plan"]["entries"][id]["execution"], "running",
			"{card}"
		);
	}
	let card = scenario.card().await;
	let [registered] = card["task_plan"]["observations"]
		.as_array()
		.unwrap()
		.as_slice()
	else {
		panic!("Expected the wait the document declares");
	};
	assert_eq!(registered["duty_id"], duty_id);
	assert_eq!(
		registered["condition"],
		"Wait for the exact archive status."
	);
	let client = scenario.app.client();
	let hook = format!("/hooks/duties/{}", trigger["id"].as_str().unwrap());
	let secret = trigger["secret"].as_str().unwrap();
	let send = async |edition: u8, state: &str| {
		use hmac::{Hmac, Mac};
		// The same body again would count as a repeated delivery.
		let payload = json!({"state":state,"edition":edition});
		let body = serde_json::to_vec(&payload).unwrap();
		let mut signer = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
		signer.update(&body);
		let signature = format!("sha256={:x}", signer.finalize().into_bytes());
		let response = client
			.request(http::Method::POST, &hook)
			.header("X-Aidash-Signature", signature)
			.body(bytes::Bytes::from(body))
			.send()
			.await
			.unwrap();
		assert_eq!(response.status_code(), 200, "{}", response.text());
		serde_json::from_slice::<Value>(response.body()).unwrap()
	};
	let mut answered = Value::Null;
	for (state, matches) in [("queued", false), ("published", true)] {
		let receipt = send(1, state).await;
		answered = receipt["event_id"].clone();
		let updated = scenario.card().await;
		assert_eq!(
			updated["task_plan"]["observations"][0]["event_id"].is_null(),
			!matches,
			"{updated}"
		);
		if matches {
			assert_eq!(
				updated["task_plan"]["observations"][0]["event_id"],
				receipt["event_id"]
			);
		}
	}

	// A wait the team keeps stays answered; one it gives up and writes again asks
	// for a new event, though its words are the same.
	let waited = intake["topology"]["duties"][0].clone();
	let mut reworded = waited.clone();
	reworded["why"] = json!("It still watches the archive.");
	let mut without = waited.clone();
	without.as_object_mut().unwrap().remove("wait");
	without["send_result"] = json!(true);
	for (revision, (duty, waits, open)) in [(reworded, 1, 0), (without, 1, 0), (waited, 2, 1)]
		.into_iter()
		.enumerate()
	{
		let revision = revision + 1;
		let mut changed = intake.clone();
		changed["topology"]["duties"] = json!([duty]);
		let change =
			json!({"revision":revision,"operations":[{"operation":"edit","task":changed}]});
		let edited = authority
			.task_plan_call(
				&scenario.runtime,
				&root,
				"task_plan_apply",
				json!({"document":change.to_string()}),
				&format!("edit-wait-{revision}"),
			)
			.await
			.unwrap();
		assert_eq!(edited["violations"], json!([]), "{edited}");
		let card = scenario.card().await;
		let observations = card["task_plan"]["observations"].as_array().unwrap();
		assert_eq!(observations.len(), waits, "{card}");
		assert_eq!(
			observations
				.iter()
				.filter(|wait| wait["event_id"].is_null())
				.count(),
			open,
			"{card}"
		);
	}
	// An event recorded before the document wrote its wait does not answer it, though
	// it is only delivered now.
	let answered: Uuid = serde_json::from_value(answered).unwrap();
	let driver = scenario.runtime.store.pool.fixture_driver();
	sqlx::query(
		"UPDATE duty_events SET outcome = 'pending', reason = NULL, task_id = NULL, run_id = NULL, delivered_at = NULL WHERE id = $1",
	)
	.bind(answered)
	.execute(driver)
	.await
	.unwrap();
	test_root(async |outside| pass(outside, &scenario.runtime, Utc::now()).await)
		.await
		.unwrap();
	let outcome: String = sqlx::query_scalar("SELECT outcome FROM duty_events WHERE id = $1")
		.bind(answered)
		.fetch_one(driver)
		.await
		.unwrap();
	assert_ne!(outcome, "pending");
	let card = scenario.card().await;
	let observations = card["task_plan"]["observations"].as_array().unwrap();
	assert!(
		observations.iter().any(|wait| wait["event_id"].is_null()),
		"{card}"
	);
	let receipt = send(2, "published").await;
	let card = scenario.card().await;
	let answers: Vec<&Value> = card["task_plan"]["observations"]
		.as_array()
		.unwrap()
		.iter()
		.map(|wait| &wait["event_id"])
		.collect();
	assert!(answers.iter().all(|event| !event.is_null()), "{card}");
	assert!(answers.contains(&&receipt["event_id"]), "{card}");

	let (status, history) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology/history", scenario.thread),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	assert!(history["initial"]["task_plan"].is_null());
	let mark = history["events"]
		.as_array()
		.unwrap()
		.iter()
		.find(|event| event["kind"] == "task_plan_revision")
		.expect("committed plan revision in Replay");
	assert_eq!(mark["snapshot"]["task_plan"]["plan"]["revision"], 1);
	assert!(mark["snapshot"]["task_plan"]["plan"]["entries"]["verification"].is_null());
}

/// A Conductor parked on a question, and a standing Duty of its requester that a
/// webhook wakes. A busy Duty skips an event, which still reaches whoever waits.
async fn parked_with_standing_duty(fixture: &common::ApplicationFixture) -> (Scenario, Run, Value) {
	enable_duty_webhooks(&fixture.application).await;
	let scenario = Scenario::open(
		fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Verify the balances from authoritative sources."}),
			),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which edition will be published?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	let (status, duty) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/duties", scenario.thread),
		json!({"title":"Archive receipt","mission":"Collect the unique receipt.",
			"agent":{"id":"research","version":"1.0.0"},
			"trigger":{"kind":"interval","every_seconds":3600}}),
	)
	.await;
	assert_eq!(status, 200, "{duty}");
	let (status, trigger) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/duties/{}/triggers", duty["id"].as_str().unwrap()),
		json!({"kind":"webhook","while_busy":"skip"}),
	)
	.await;
	assert_eq!(status, 200, "{trigger}");
	(scenario, root, trigger)
}

async fn apply_plan(
	scenario: &Scenario,
	root: &Run,
	revision: u64,
	operation: Value,
	key: &str,
) -> Value {
	use aidash_server::authorization::services::execution::StepAuthority;

	let change = json!({"revision":revision,"operations":[operation]});
	let applied =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, root).await)
			.await
			.unwrap()
			.task_plan_call(
				&scenario.runtime,
				root,
				"task_plan_apply",
				json!({"document":change.to_string()}),
				key,
			)
			.await
			.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
	applied
}

fn plan_task(id: &str, duty: Value) -> Value {
	let mut team = document();
	team["duties"] = json!([duty]);
	json!({"id":id,"deliverable":"Accepted receipts",
		"completion_criteria":"Cites the source.","topology":team,"dependencies":[]})
}

fn receipts_task(duty: Value) -> Value {
	plan_task("receipts", duty)
}

async fn set_task_status_in_fixture(scenario: &Scenario, task: Uuid, status: &str) {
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
		vec![aidash_server::database::lock_order::LockKey::Uuid(task)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update.value("status", status).and_where(
				reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(task)),
			);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

async fn complete_task_in_fixture(scenario: &Scenario, task: Uuid) {
	set_task_status_in_fixture(scenario, task, "COMPLETED").await;
}

async fn deny_thread_read(scenario: &Scenario, thread: Uuid, rule_id: &str) {
	let (status, current) = common::get(
		&scenario.app,
		&common::administrator_token(&scenario.runtime.store.pool).await,
		"/api/authorization/acme",
	)
	.await;
	assert_eq!(status, 200, "{current}");
	let mut policy = current["bundle"].clone();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id": rule_id,
		"effect": "deny",
		"subjects": {"ids": ["alice"]},
		"actions": ["thread.read"],
		"resources": {"kinds": ["thread"], "ids": [thread]},
	}));
	common::replace_policy(&scenario.runtime.store, "acme", policy).await;
}

/// An event that is recorded and delivered after a document read which events came
/// before it, but before its wait is visible, answers that wait once (#1659, ADR 0266).
#[rstest::rstest]
#[tokio::test]
async fn an_event_delivered_while_its_wait_is_written_wakes_the_conductor_once(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// Arrange: an event that matches came before the document.
	let (scenario, root, trigger) = parked_with_standing_duty(&fixture).await;
	let send = async |edition: u8| -> Uuid {
		let body = json!({"state":"published","edition":edition}).to_string();
		let (status, receipt) = send_event(
			&fixture.application,
			trigger["url"].as_str().unwrap(),
			trigger["secret"].as_str().unwrap(),
			body.as_bytes(),
		)
		.await;
		assert_eq!(status, 200, "{receipt}");
		serde_json::from_value(receipt["event_id"].clone()).unwrap()
	};
	send(1).await;
	let driver = scenario.runtime.store.pool.fixture_driver();

	// Act: the wait cannot be written until the next event was delivered.
	let mut barrier = driver.begin().await.unwrap();
	sqlx::query("LOCK TABLE duty_plan_waits IN SHARE MODE")
		.execute(&mut *barrier)
		.await
		.unwrap();
	let duty = json!({"kind":"standing","id":"archive","why":"It watches the archive.",
		"duty":trigger["duty_id"],
		"wait":{"condition":"The archive was published.","matches":{"state":"published"}}});
	let (_, during) = tokio::join!(
		apply_plan(
			&scenario,
			&root,
			0,
			json!({"operation":"append","task":receipts_task(duty)}),
			"wait-in-a-race",
		),
		async {
			tokio::time::timeout(std::time::Duration::from_secs(20), async {
				while sqlx::query_scalar::<_, i64>(
					"SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE 'INSERT INTO \"duty_plan_waits\"%'",
				)
				.fetch_one(driver)
				.await
				.unwrap() == 0
				{
					tokio::time::sleep(std::time::Duration::from_millis(10)).await;
				}
			})
			.await
			.expect("the document writes its wait");
			let event = send(2).await;
			let outcome: String =
				sqlx::query_scalar("SELECT outcome FROM duty_events WHERE id = $1")
					.bind(event)
					.fetch_one(driver)
					.await
					.unwrap();
			assert_ne!(outcome, "pending", "it was delivered already");
			barrier.commit().await.unwrap();
			event
		}
	);
	let answer = async || scenario.card().await["task_plan"]["observations"][0]["event_id"].clone();
	assert!(answer().await.is_null(), "nobody saw the wait yet");
	for _ in 0..2 {
		test_root(async |outside| pass(outside, &scenario.runtime, Utc::now()).await)
			.await
			.unwrap();
	}

	// Assert: the event of the race answered, not the one before the document.
	assert_eq!(answer().await, json!(during));
	let woken: Vec<String> = sqlx::query_scalar(
		"SELECT reason FROM run_activations WHERE run_id = $1 AND reason LIKE 'duty_event:%'",
	)
	.bind(root.id)
	.fetch_all(driver)
	.await
	.unwrap();
	assert_eq!(woken, [format!("duty_event:{during}")]);
}

/// The Card's next request holds Duties of its own. The result that the team of an
/// earlier one owes a standing Duty still reaches it once, whereas dropping
/// `send_result` before a Task finishes sends no stale result (#1659, ADR 0266).
#[rstest::rstest]
#[tokio::test]
async fn the_next_request_keeps_the_result_an_ended_team_owes(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// Arrange: an earlier request completed while subscribed, and a second team
	// drops `send_result` before its Task finishes.
	let (scenario, root, trigger) = parked_with_standing_duty(&fixture).await;
	let standing = |why: &str, send_result: bool| {
		json!({"kind":"standing","id":"archive","why":why,
			"duty":trigger["duty_id"],"send_result":send_result})
	};
	let (status, opened) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/threads",
		json!({
			"request":"Check the earlier receipts.",
			"node":aidash_domain::nodes::NodeName::derived("acme"),
			"task_model":{"model":{"id":"model","version":"1.0.0"}}
		}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	let driver = scenario.runtime.store.pool.fixture_driver();
	let earlier_thread: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
	let earlier: Uuid = sqlx::query_scalar("SELECT id FROM tasks WHERE thread_id = $1")
		.bind(earlier_thread)
		.fetch_one(driver)
		.await
		.unwrap();
	complete_task_in_fixture(&scenario, earlier).await;

	apply_plan(
		&scenario,
		&root,
		0,
		json!({"operation":"append","task":receipts_task(standing("It keeps the receipts.", true))}),
		"first-request",
	)
	.await;
	let team: Uuid = sqlx::query_scalar("SELECT task_id FROM duty_seats")
		.fetch_one(driver)
		.await
		.unwrap();
	let moved =
		sqlx::query("UPDATE duty_seats SET task_id = $1, root_task_id = $1 WHERE task_id = $2")
			.bind(earlier)
			.bind(team)
			.execute(driver)
			.await
			.unwrap()
			.rows_affected();
	assert_eq!(moved, 1);

	let wait = json!({"condition":"The archive was published.","matches":{"state":"published"}});
	let standing_with_wait = |why: &str, send_result: bool| {
		json!({"kind":"standing","id":"archive","why":why,
			"duty":trigger["duty_id"],"wait":wait,"send_result":send_result})
	};
	apply_plan(
		&scenario,
		&root,
		1,
		json!({"operation":"append","task":plan_task("unsubscribed", standing_with_wait("Subscribed while open.", true))}),
		"unsubscribed-append",
	)
	.await;
	let unsubscribed_team: Uuid =
		sqlx::query_scalar("SELECT task_id FROM duty_seats WHERE task_id <> $1")
			.bind(earlier)
			.fetch_one(driver)
			.await
			.unwrap();

	// Act: drop `send_result` while `unsubscribed_team` is still open, then complete it;
	// and apply the next request's document before the scheduler settles `earlier`.
	apply_plan(
		&scenario,
		&root,
		2,
		json!({"operation":"edit","task":plan_task("unsubscribed", standing_with_wait("Unsubscribed before end.", false))}),
		"unsubscribed-edit",
	)
	.await;
	complete_task_in_fixture(&scenario, unsubscribed_team).await;

	apply_plan(
		&scenario,
		&root,
		3,
		json!({"operation":"edit","task":receipts_task(standing("It still keeps the receipts.", true))}),
		"next-request",
	)
	.await;
	for _ in 0..2 {
		test_root(async |outside| pass(outside, &scenario.runtime, Utc::now()).await)
			.await
			.unwrap();
	}

	// Assert: only the completed earlier request published a result; the pre-end
	// unsubscribed team published none, and the next request stays independent.
	let results: Vec<Value> = sqlx::query_scalar(
		"SELECT payload->'task_id' FROM duty_events WHERE source = 'thread_result'",
	)
	.fetch_all(driver)
	.await
	.unwrap();
	assert_eq!(results, [json!(earlier)]);
	let mut open: Vec<(Uuid, bool)> =
		sqlx::query_as("SELECT task_id, send_result FROM duty_seats WHERE settled_at IS NULL")
			.fetch_all(driver)
			.await
			.unwrap();
	open.sort();
	let mut expected = vec![(unsubscribed_team, false), (team, true)];
	expected.sort();
	assert_eq!(open, expected);
}

#[derive(Clone, Copy)]
enum CatchUpBoundary {
	Authorized,
	SourceThreadRevoked,
	DutyThreadRevoked,
	DutyHalted,
	EventFailed,
	EventHidden,
}

/// Catch-up enforces the same requester authorization, Duty halt, and event
/// visibility boundary as live observation fan-out (#1659, ADR 0266).
#[rstest::rstest]
#[case::authorized(CatchUpBoundary::Authorized, true)]
#[case::source_thread_revoked(CatchUpBoundary::SourceThreadRevoked, false)]
#[case::duty_thread_revoked(CatchUpBoundary::DutyThreadRevoked, false)]
#[case::duty_halted(CatchUpBoundary::DutyHalted, false)]
#[case::event_failed(CatchUpBoundary::EventFailed, false)]
#[case::event_hidden(CatchUpBoundary::EventHidden, false)]
#[tokio::test]
async fn catch_up_enforces_current_authorization_and_visibility(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] case: CatchUpBoundary,
	#[case] should_wake: bool,
) {
	// Arrange: three separate Threads for the Card, the standing Duty, and the
	// source team whose ThreadResult races with wait registration.
	enable_duty_webhooks(&fixture.application).await;
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Verify the balances from authoritative sources."}),
			),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which edition will be published?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	let open_thread = async |request: &str| -> (Uuid, Uuid) {
		let (status, opened) = common::post(
			&scenario.app,
			&scenario.token,
			"/api/threads",
			json!({
				"request": request,
				"node": aidash_domain::nodes::NodeName::derived("acme"),
				"task_model": {"model": {"id": "model", "version": "1.0.0"}}
			}),
		)
		.await;
		assert_eq!(status, 200, "{opened}");
		let thread: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
		let task: Uuid = sqlx::query_scalar("SELECT id FROM tasks WHERE thread_id = $1")
			.bind(thread)
			.fetch_one(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		(thread, task)
	};
	let (duty_home, _) = open_thread("Standing Duty home.").await;
	let (status, duty) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{duty_home}/duties"),
		json!({"title":"Archive receipt","mission":"Collect the unique receipt.",
			"agent":{"id":"research","version":"1.0.0"},
			"trigger":{"kind":"interval","every_seconds":3600}}),
	)
	.await;
	assert_eq!(status, 200, "{duty}");
	let duty_id: Uuid = serde_json::from_value(duty["id"].clone()).unwrap();
	let duty_thread: Uuid = serde_json::from_value(duty["thread_id"].clone()).unwrap();
	let (status, trigger) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/duties/{duty_id}/triggers"),
		json!({"kind":"webhook","while_busy":"skip"}),
	)
	.await;
	assert_eq!(status, 200, "{trigger}");

	let (source_thread, source_task) = open_thread("Source team thread.").await;
	let driver = scenario.runtime.store.pool.fixture_driver();
	sqlx::query(
		"INSERT INTO duty_seats (id, tenant, thread_id, task_id, root_task_id, name, duty_id, standing, send_result, created_at)
		 SELECT gen_random_uuid(), t.tenant, t.thread_id, t.id, t.id, 'archive', $1, true, true, clock_timestamp()
		 FROM tasks t WHERE t.id = $2",
	)
	.bind(duty_id)
	.bind(source_task)
	.execute(driver)
	.await
	.unwrap();
	complete_task_in_fixture(&scenario, source_task).await;

	// Act: block wait insertion while the source team's ThreadResult is recorded
	// and delivered under full authority, then apply the revocation or state change
	// before catch-up runs.
	let mut barrier = driver.begin().await.unwrap();
	sqlx::query("LOCK TABLE duty_plan_waits IN SHARE MODE")
		.execute(&mut *barrier)
		.await
		.unwrap();
	let waited_duty = json!({"kind":"standing","id":"archive","why":"It watches team results.",
		"duty":duty_id,
		"wait":{"condition":"The source team completed.","matches":{"status":"completed"}}});
	let (_, result_event) = tokio::join!(
		apply_plan(
			&scenario,
			&root,
			0,
			json!({"operation":"append","task":receipts_task(waited_duty)}),
			"catch-up-auth-race",
		),
		async {
			tokio::time::timeout(std::time::Duration::from_secs(20), async {
				while sqlx::query_scalar::<_, i64>(
					"SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE 'INSERT INTO \"duty_plan_waits\"%'",
				)
				.fetch_one(driver)
				.await
				.unwrap() == 0
				{
					tokio::time::sleep(std::time::Duration::from_millis(10)).await;
				}
			})
			.await
			.expect("the document writes its wait");
			let runtime = scenario.runtime.clone();
			let pass_task = tokio::spawn(async move {
				test_root(async |outside| pass(outside, &runtime, Utc::now()).await).await
			});
			let event_id = tokio::time::timeout(std::time::Duration::from_secs(20), async {
				loop {
					let row: Option<(Uuid, String, bool)> = sqlx::query_as(
						"SELECT id, outcome, observed_at IS NOT NULL FROM duty_events WHERE duty_id = $1 AND source = 'thread_result'",
					)
					.bind(duty_id)
					.fetch_optional(driver)
					.await
					.unwrap();
					if let Some((event_id, outcome, observed)) = row
						&& outcome != "pending"
						&& observed
					{
						return event_id;
					}
					tokio::time::sleep(std::time::Duration::from_millis(10)).await;
				}
			})
			.await
			.expect("the ThreadResult was offered before the wait committed");
			barrier.commit().await.unwrap();
			pass_task.await.unwrap().unwrap();
			event_id
		}
	);
	assert!(
		scenario.card().await["task_plan"]["observations"][0]["event_id"].is_null(),
		"nobody saw the wait yet"
	);

	match case {
		CatchUpBoundary::Authorized => {}
		CatchUpBoundary::SourceThreadRevoked => {
			deny_thread_read(&scenario, source_thread, "deny-source-thread-read").await;
		}
		CatchUpBoundary::DutyThreadRevoked => {
			deny_thread_read(&scenario, duty_thread, "deny-duty-thread-read").await;
		}
		CatchUpBoundary::DutyHalted => {
			let (status, paused) = common::post(
				&scenario.app,
				&scenario.token,
				&format!("/api/duties/{duty_id}/pause"),
				Value::Null,
			)
			.await;
			assert_eq!(status, 200, "{paused}");
		}
		CatchUpBoundary::EventFailed => {
			sqlx::query("UPDATE duty_events SET outcome = 'failed' WHERE id = $1")
				.bind(result_event)
				.execute(driver)
				.await
				.unwrap();
		}
		CatchUpBoundary::EventHidden => {
			sqlx::query("UPDATE duty_events SET payload_visible = false WHERE id = $1")
				.bind(result_event)
				.execute(driver)
				.await
				.unwrap();
		}
	}

	for _ in 0..2 {
		test_root(async |outside| pass(outside, &scenario.runtime, Utc::now()).await)
			.await
			.unwrap();
	}

	// Assert
	let card_event = scenario.card().await["task_plan"]["observations"][0]["event_id"].clone();
	let (wait_event, wait_released, wait_caught_up): (Option<Uuid>, bool, bool) = sqlx::query_as(
		"SELECT event_id, released_at IS NOT NULL, caught_up_at IS NOT NULL FROM duty_plan_waits WHERE duty_id = $1",
	)
	.bind(duty_id)
	.fetch_one(driver)
	.await
	.unwrap();
	let still_awaited: Option<String> = sqlx::query_scalar(
		"SELECT s.name FROM duty_seats s JOIN duty_plan_waits w ON w.id = s.wait_id \
		 WHERE w.thread_id = $1 AND w.event_id IS NULL AND w.released_at IS NULL AND s.ended_at IS NULL",
	)
	.bind(scenario.thread)
	.fetch_optional(driver)
	.await
	.unwrap();
	let woken: Vec<String> = sqlx::query_scalar(
		"SELECT reason FROM run_activations WHERE run_id = $1 AND reason LIKE 'duty_event:%'",
	)
	.bind(root.id)
	.fetch_all(driver)
	.await
	.unwrap();
	assert!(wait_caught_up, "catch-up settled the wait once");
	assert!(!wait_released);
	if should_wake {
		assert_eq!(wait_event, Some(result_event));
		assert_eq!(card_event, json!(result_event));
		assert_eq!(still_awaited, None);
		assert_eq!(woken, [format!("duty_event:{result_event}")]);
	} else {
		assert_eq!(wait_event, None);
		assert!(card_event.is_null(), "{card_event}");
		assert_eq!(still_awaited.as_deref(), Some("archive"));
		assert!(woken.is_empty(), "{woken:?}");
	}
}

/// A stale credential refusal during catch-up must retry against the rotated
/// requester credential rather than permanently consuming `caught_up_at`, while
/// a genuine refusal against the current credential still settles the wait
/// unanswered (#1659, ADR 0266).
#[rstest::rstest]
#[case::rotated_credential_retries(true)]
#[case::current_credential_revoked(false)]
#[tokio::test]
async fn catch_up_retries_stale_credential_refusal(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] rotate_to_fresh_credential: bool,
) {
	// Arrange: observe a matching ThreadResult while the wait insert is blocked.
	enable_duty_webhooks(&fixture.application).await;
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Verify the balances from authoritative sources."}),
			),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which edition will be published?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	let open_thread = async |request: &str| -> (Uuid, Uuid) {
		let (status, opened) = common::post(
			&scenario.app,
			&scenario.token,
			"/api/threads",
			json!({
				"request": request,
				"node": aidash_domain::nodes::NodeName::derived("acme"),
				"task_model": {"model": {"id": "model", "version": "1.0.0"}}
			}),
		)
		.await;
		assert_eq!(status, 200, "{opened}");
		let thread: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
		let task: Uuid = sqlx::query_scalar("SELECT id FROM tasks WHERE thread_id = $1")
			.bind(thread)
			.fetch_one(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		(thread, task)
	};
	let (duty_home, _) = open_thread("Standing Duty home.").await;
	let (status, duty) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{duty_home}/duties"),
		json!({"title":"Archive receipt","mission":"Collect the unique receipt.",
			"agent":{"id":"research","version":"1.0.0"},
			"trigger":{"kind":"interval","every_seconds":3600}}),
	)
	.await;
	assert_eq!(status, 200, "{duty}");
	let duty_id: Uuid = serde_json::from_value(duty["id"].clone()).unwrap();
	let (status, trigger) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/duties/{duty_id}/triggers"),
		json!({"kind":"webhook","while_busy":"skip"}),
	)
	.await;
	assert_eq!(status, 200, "{trigger}");
	let driver = scenario.runtime.store.pool.fixture_driver();
	let stale_credential: Uuid =
		sqlx::query_scalar("SELECT credential_id FROM duties WHERE id = $1")
			.bind(duty_id)
			.fetch_one(driver)
			.await
			.unwrap();
	let fresh_issued = common::issued_credential(&scenario.runtime.store, "acme", "alice").await;
	let fresh_credential: Uuid =
		serde_json::from_value(fresh_issued["credential"]["id"].clone()).unwrap();
	assert_ne!(stale_credential, fresh_credential);

	let (_, source_task) = open_thread("Source team thread.").await;
	sqlx::query(
		"INSERT INTO duty_seats (id, tenant, thread_id, task_id, root_task_id, name, duty_id, standing, send_result, created_at)
		 SELECT gen_random_uuid(), t.tenant, t.thread_id, t.id, t.id, 'archive', $1, true, true, clock_timestamp()
		 FROM tasks t WHERE t.id = $2",
	)
	.bind(duty_id)
	.bind(source_task)
	.execute(driver)
	.await
	.unwrap();
	complete_task_in_fixture(&scenario, source_task).await;

	let mut wait_barrier = driver.begin().await.unwrap();
	sqlx::query("LOCK TABLE duty_plan_waits IN SHARE MODE")
		.execute(&mut *wait_barrier)
		.await
		.unwrap();
	let waited_duty = json!({"kind":"standing","id":"archive","why":"It watches team results.",
		"duty":duty_id,
		"wait":{"condition":"The source team completed.","matches":{"status":"completed"}}});
	let (_, result_event) = tokio::join!(
		apply_plan(
			&scenario,
			&root,
			0,
			json!({"operation":"append","task":receipts_task(waited_duty)}),
			"catch-up-stale-cred-race",
		),
		async {
			tokio::time::timeout(std::time::Duration::from_secs(20), async {
				while sqlx::query_scalar::<_, i64>(
					"SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE 'INSERT INTO \"duty_plan_waits\"%'",
				)
				.fetch_one(driver)
				.await
				.unwrap() == 0
				{
					tokio::time::sleep(std::time::Duration::from_millis(10)).await;
				}
			})
			.await
			.expect("the document writes its wait");
			let runtime = scenario.runtime.clone();
			let pass_task = tokio::spawn(async move {
				test_root(async |outside| pass(outside, &runtime, Utc::now()).await).await
			});
			let event_id = tokio::time::timeout(std::time::Duration::from_secs(20), async {
				loop {
					let row: Option<(Uuid, String, bool)> = sqlx::query_as(
						"SELECT id, outcome, observed_at IS NOT NULL FROM duty_events WHERE duty_id = $1 AND source = 'thread_result'",
					)
					.bind(duty_id)
					.fetch_optional(driver)
					.await
					.unwrap();
					if let Some((event_id, outcome, observed)) = row
						&& outcome != "pending"
						&& observed
					{
						return event_id;
					}
					tokio::time::sleep(std::time::Duration::from_millis(10)).await;
				}
			})
			.await
			.expect("the ThreadResult was offered before the wait committed");
			wait_barrier.commit().await.unwrap();
			pass_task.await.unwrap().unwrap();
			event_id
		}
	);
	assert!(
		scenario.card().await["task_plan"]["observations"][0]["event_id"].is_null(),
		"the wait committed after the event was already observed"
	);

	// Act: pause catch-up after `with_requester_lease` snapshots `stale_credential`
	// and before `Access::scoped` reads `authorization_credentials`, then revoke
	// `stale_credential` (rotating the Duty to `fresh_credential` in the retry case).
	let mut auth_barrier = driver.begin().await.unwrap();
	sqlx::query("LOCK TABLE authorization_credentials IN ACCESS EXCLUSIVE MODE")
		.execute(&mut *auth_barrier)
		.await
		.unwrap();
	let runtime = scenario.runtime.clone();
	let pass_task = tokio::spawn(async move {
		test_root(async |outside| pass(outside, &runtime, Utc::now()).await).await
	});
	tokio::time::timeout(std::time::Duration::from_secs(20), async {
		while sqlx::query_scalar::<_, i64>(
			"SELECT count(*) FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE '%authorization_credentials%'",
		)
		.fetch_one(driver)
		.await
		.unwrap() == 0
		{
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("catch-up blocks opening Access after snapshotting the Duty credential");
	if rotate_to_fresh_credential {
		sqlx::query(
			"UPDATE duties SET credential_id = $1, updated_at = clock_timestamp() WHERE id = $2",
		)
		.bind(fresh_credential)
		.bind(duty_id)
		.execute(&mut *auth_barrier)
		.await
		.unwrap();
	}
	sqlx::query(
		"UPDATE authorization_credentials SET revoked_at = clock_timestamp() WHERE id = $1",
	)
	.bind(stale_credential)
	.execute(&mut *auth_barrier)
	.await
	.unwrap();
	auth_barrier.commit().await.unwrap();
	pass_task.await.unwrap().unwrap();

	// Assert: the Duty held the scenario's own Credential, which is revoked now.
	let fresh_token = fresh_issued["token"].as_str().unwrap();
	let card_event =
		scenario.card_as(fresh_token).await["task_plan"]["observations"][0]["event_id"].clone();
	let (wait_event, wait_released, wait_caught_up): (Option<Uuid>, bool, bool) = sqlx::query_as(
		"SELECT event_id, released_at IS NOT NULL, caught_up_at IS NOT NULL FROM duty_plan_waits WHERE duty_id = $1",
	)
	.bind(duty_id)
	.fetch_one(driver)
	.await
	.unwrap();
	let still_awaited: Option<String> = sqlx::query_scalar(
		"SELECT s.name FROM duty_seats s JOIN duty_plan_waits w ON w.id = s.wait_id \
		 WHERE w.thread_id = $1 AND w.event_id IS NULL AND w.released_at IS NULL AND s.ended_at IS NULL",
	)
	.bind(scenario.thread)
	.fetch_optional(driver)
	.await
	.unwrap();
	let woken: Vec<String> = sqlx::query_scalar(
		"SELECT reason FROM run_activations WHERE run_id = $1 AND reason LIKE 'duty_event:%'",
	)
	.bind(root.id)
	.fetch_all(driver)
	.await
	.unwrap();
	assert!(wait_caught_up, "catch-up settled the wait once");
	assert!(!wait_released);
	if rotate_to_fresh_credential {
		assert_eq!(wait_event, Some(result_event));
		assert_eq!(card_event, json!(result_event));
		assert_eq!(still_awaited, None);
		assert_eq!(woken, [format!("duty_event:{result_event}")]);
	} else {
		assert_eq!(wait_event, None);
		assert!(card_event.is_null(), "{card_event}");
		assert_eq!(still_awaited.as_deref(), Some("archive"));
		assert!(woken.is_empty(), "{woken:?}");
	}
}

/// An explicit stop of a running team releases its waits and ends created Duty Seats,
/// while preserving standing Duty `send_result` subscriptions until the team's Task
/// reaches a terminal status (#1659, ADR 0266).
#[rstest::rstest]
#[tokio::test]
async fn an_explicit_team_stop_keeps_standing_duty_send_result_until_the_task_ends(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// Arrange: a planned task holds both a standing Duty with send_result+wait and a Duty Seat.
	let (scenario, root, trigger) = parked_with_standing_duty(&fixture).await;
	let duty_id: Uuid = serde_json::from_value(trigger["duty_id"].clone()).unwrap();
	let mut team_doc = document();
	team_doc["duties"] = json!([
		{
			"kind": "standing",
			"id": "archive",
			"why": "It receives the team's terminal result.",
			"duty": duty_id,
			"send_result": true,
			"wait": {"condition": "The archive was published.", "matches": {"state": "published"}}
		},
		{
			"kind": "seat",
			"id": "nightly",
			"why": "It checks while the team runs.",
			"duty": {
				"title": "Nightly check",
				"mission": "Check the ledger.",
				"agent": {"id": "research", "version": "1.0.0"},
				"triggers": [{"kind": "interval", "every_seconds": 3600, "instruction": "Every hour."}]
			}
		}
	]);
	apply_plan(
		&scenario,
		&root,
		0,
		json!({"operation":"append","task":{
			"id":"receipts","deliverable":"Accepted receipts",
			"completion_criteria":"Cites the source.","topology":team_doc,"dependencies":[]}}),
		"append-stop-target",
	)
	.await;
	let driver = scenario.runtime.store.pool.fixture_driver();
	let team_task: Uuid =
		sqlx::query_scalar("SELECT task_id FROM duty_seats WHERE standing = true")
			.fetch_one(driver)
			.await
			.unwrap();

	// Act 1: explicitly stop the still-running team via Task Plan stop.
	apply_plan(
		&scenario,
		&root,
		1,
		json!({"operation":"stop","id":"receipts","reason":"Stop explicitly while running."}),
		"stop-running-team",
	)
	.await;
	test_root(async |outside| pass(outside, &scenario.runtime, Utc::now()).await)
		.await
		.unwrap();

	// Assert 1: Duty Seat ended and wait was released, while standing send_result stays open.
	let seat_ended: (bool, bool) = sqlx::query_as(
		"SELECT ended_at IS NOT NULL, settled_at IS NOT NULL FROM duty_seats WHERE standing = false",
	)
	.fetch_one(driver)
	.await
	.unwrap();
	assert_eq!(seat_ended, (true, true));
	let wait_released: bool = sqlx::query_scalar(
		"SELECT released_at IS NOT NULL FROM duty_plan_waits WHERE duty_id = $1",
	)
	.bind(duty_id)
	.fetch_one(driver)
	.await
	.unwrap();
	assert!(wait_released);
	let standing_before_end: (bool, bool, bool) = sqlx::query_as(
		"SELECT ended_at IS NULL, settled_at IS NULL, send_result FROM duty_seats WHERE standing = true",
	)
	.fetch_one(driver)
	.await
	.unwrap();
	assert_eq!(standing_before_end, (true, true, true));
	let results_before: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM duty_events WHERE duty_id = $1 AND source = 'thread_result'",
	)
	.bind(duty_id)
	.fetch_one(driver)
	.await
	.unwrap();
	assert_eq!(results_before, 0);

	// Act 2: the team's Task reaches its terminal CANCELLED status.
	set_task_status_in_fixture(&scenario, team_task, "CANCELLED").await;
	test_root(async |outside| pass(outside, &scenario.runtime, Utc::now()).await)
		.await
		.unwrap();

	// Assert 2: the standing Duty receives the terminal result once and the seat settles.
	let results: Vec<(Value, Value)> = sqlx::query_as(
		"SELECT payload->'task_id', payload->'status' FROM duty_events WHERE duty_id = $1 AND source = 'thread_result'",
	)
	.bind(duty_id)
	.fetch_all(driver)
	.await
	.unwrap();
	assert_eq!(results, [(json!(team_task), json!("cancelled"))]);
	let standing_settled: bool =
		sqlx::query_scalar("SELECT settled_at IS NOT NULL FROM duty_seats WHERE standing = true")
			.fetch_one(driver)
			.await
			.unwrap();
	assert!(standing_settled);
}

/// #1659, ADR 0266: Aidash creates a Duty Seat's Duty as the requester when the
/// team starts, keeps it while the document does, and ends it for good after.
#[rstest::rstest]
#[tokio::test]
async fn a_duty_seat_lives_as_long_as_the_document_that_holds_it(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::StepAuthority;

	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Verify the balances from authoritative sources."}),
			),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which edition will be published?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	let seat = |mission: &str, why: &str| {
		json!({"kind":"seat","id":"nightly","why":why,"duty":{
			"title":"Nightly check","mission":mission,
			"agent":{"id":"research","version":"1.0.0"},
			"triggers":[{"kind":"interval","every_seconds":3600,"instruction":"Every hour."}]}})
	};
	let apply = async |key: &str, operation: Value, revision: u64| {
		let authority = test_root(async |outside| {
			StepAuthority::begin(outside, &scenario.runtime, &root).await
		})
		.await
		.unwrap();
		let change = json!({"revision":revision,"operations":[operation]});
		authority
			.task_plan_call(
				&scenario.runtime,
				&root,
				"task_plan_apply",
				json!({"document":change.to_string()}),
				key,
			)
			.await
			.unwrap()
	};
	let entry = |duty: Value| {
		let mut team = document();
		team["duties"] = json!([duty]);
		json!({"operation":"append","task":{
			"id":"ledger","deliverable":"Accepted ledger","completion_criteria":"Cites the source.",
			"topology":team,"dependencies":[]}})
	};
	let duties = async || {
		let (status, duties) = common::get(&scenario.app, &scenario.token, "/api/duties").await;
		assert_eq!(status, 200, "{duties}");
		duties
			.as_array()
			.unwrap_or_else(|| panic!("a list of Duties: {duties}"))
			.clone()
	};

	// Act: a Seat nothing may open is refused before anything is created.
	let mut nobody = seat("Check the ledger.", "It runs every hour.");
	nobody["duty"]["agent"]["id"] = json!("no-such-agent");
	let refused = apply("unusable-seat", entry(nobody), 0).await;
	assert_eq!(
		refused["violations"][0]["code"], "duty_seat_unusable",
		"{refused}"
	);
	assert!(duties().await.is_empty());

	// Act: the same call twice creates one Duty.
	let first = seat("Check the ledger.", "It runs every hour.");
	let applied = apply("seat", entry(first.clone()), 0).await;
	assert_eq!(applied["violations"], json!([]), "{applied}");
	assert_eq!(apply("seat", entry(first), 0).await, applied);
	let created = duties().await;
	let [duty] = created.as_slice() else {
		panic!("one Duty, not {created:?}");
	};
	assert_eq!(duty["title"], "Nightly check");
	assert_eq!(duty["status"], "active");
	assert_eq!(duty["document_seat"], true);
	let duty_id = duty["id"].as_str().unwrap().to_owned();

	// Assert: it takes no trigger but its own, since it ends without its person.
	let (status, added) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/duties/{duty_id}/triggers"),
		json!({"kind":"node_event"}),
	)
	.await;
	assert_eq!(status, 400, "{added}");
	assert!(
		added.to_string().contains("a Thread created this Duty"),
		"{added}"
	);

	// Act: the entry leaves the plan.
	let stopped = apply(
		"stop-entry",
		json!({"operation":"stop","id":"ledger","reason":"The ledger is no longer needed."}),
		1,
	)
	.await;
	assert_eq!(stopped["violations"], json!([]), "{stopped}");
	test_root(async |outside| pass(outside, &scenario.runtime, Utc::now()).await)
		.await
		.unwrap();

	// Assert: it ended for good, whoever asks.
	let (status, ended) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/duties/{duty_id}"),
	)
	.await;
	assert_eq!(status, 200, "{ended}");
	assert_eq!(ended["duty"]["status"], "ended", "{ended}");
	assert_eq!(ended["duty"]["halt"], "thread_ended", "{ended}");
	let (status, resumed) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/duties/{duty_id}/resume"),
		json!({}),
	)
	.await;
	assert_eq!(status, 409, "{resumed}");
}

/// Retiring a standing-Duty seat whose Task already finished (so `settled_at`
/// is set) while its `wait` is still unanswered releases the wait and sets
/// `ended_at` without resending its result (#1659, ADR 0266).
#[rstest::rstest]
#[tokio::test]
async fn retiring_a_settled_standing_seat_releases_its_wait_without_resending(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	enable_duty_webhooks(&fixture.application).await;
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Verify the balances from authoritative sources."}),
			),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which edition will be published?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	let (status, standing) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/duties", scenario.thread),
		json!({"title":"Archive receipt","mission":"Collect the unique receipt.",
			"agent":{"id":"research","version":"1.0.0"},
			"trigger":{"kind":"interval","every_seconds":3600}}),
	)
	.await;
	assert_eq!(status, 200, "{standing}");
	assert_eq!(standing["document_seat"], false, "{standing}");
	let duty_id: Uuid = serde_json::from_value(standing["id"].clone()).unwrap();
	let (status, listed) =
		common::get(&scenario.app, &scenario.token, "/api/duties?scope=mine").await;
	assert_eq!(status, 200, "{listed}");
	assert!(
		listed
			.as_array()
			.unwrap()
			.iter()
			.any(|row| row["id"] == json!(duty_id) && row["document_seat"] == false),
		"{listed}"
	);
	let (status, trigger) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/duties/{duty_id}/triggers"),
		json!({"kind":"webhook","while_busy":"skip"}),
	)
	.await;
	assert_eq!(status, 200, "{trigger}");

	let waited = json!({"kind":"standing","id":"archive","why":"It watches and records results.",
		"duty":duty_id,"send_result":true,
		"wait":{"condition":"The archive receipt arrived.","matches":{"state":"published"}}});
	let applied = apply_plan(
		&scenario,
		&root,
		0,
		json!({"operation":"append","task":receipts_task(waited)}),
		"standing-wait-and-result",
	)
	.await;
	assert_eq!(applied["violations"], json!([]), "{applied}");

	let driver = scenario.runtime.store.pool.fixture_driver();
	let (seat_id, seat_thread, seat_task, wait_id): (Uuid, Uuid, Uuid, Uuid) = sqlx::query_as(
		"SELECT id, thread_id, task_id, wait_id FROM duty_seats WHERE duty_id = $1 AND standing = true",
	)
	.bind(duty_id)
	.fetch_one(driver)
	.await
	.unwrap();
	complete_task_in_fixture(&scenario, seat_task).await;
	test_root(async |outside| pass(outside, &scenario.runtime, Utc::now()).await)
		.await
		.unwrap();

	let (settled_before, ended_before): (bool, bool) = sqlx::query_as(
		"SELECT settled_at IS NOT NULL, ended_at IS NOT NULL FROM duty_seats WHERE id = $1",
	)
	.bind(seat_id)
	.fetch_one(driver)
	.await
	.unwrap();
	assert!(settled_before);
	assert!(!ended_before);
	let events_before: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM duty_events WHERE duty_id = $1 AND source = 'thread_result'",
	)
	.bind(duty_id)
	.fetch_one(driver)
	.await
	.unwrap();
	assert_eq!(events_before, 1);

	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				assert_eq!(
					aidash_server::apps::workspaces::repositories::duty_seats::awaited(
						&mut *tx,
						scenario.thread,
					)
					.await?
					.as_deref(),
					Some("archive")
				);
				aidash_server::apps::workspaces::repositories::duty_seats::end(
					&mut *tx,
					"acme",
					seat_thread,
					Some(&[seat_id]),
				)
				.await?;
				assert_eq!(
					aidash_server::apps::workspaces::repositories::duty_seats::awaited(
						&mut *tx,
						scenario.thread,
					)
					.await?,
					None
				);
				Ok(())
			})
			.await
	})
	.await
	.unwrap();

	let (ended_after, send_result_after, wait_released): (bool, bool, bool) = sqlx::query_as(
		"SELECT s.ended_at IS NOT NULL, s.send_result, w.released_at IS NOT NULL \
		 FROM duty_seats s JOIN duty_plan_waits w ON w.id = s.wait_id WHERE s.id = $1 AND w.id = $2",
	)
	.bind(seat_id)
	.bind(wait_id)
	.fetch_one(driver)
	.await
	.unwrap();
	assert!(ended_after);
	assert!(!send_result_after);
	assert!(wait_released);

	test_root(async |outside| pass(outside, &scenario.runtime, Utc::now()).await)
		.await
		.unwrap();
	let events_after: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM duty_events WHERE duty_id = $1 AND source = 'thread_result'",
	)
	.bind(duty_id)
	.fetch_one(driver)
	.await
	.unwrap();
	assert_eq!(events_after, 1);
}

#[rstest::rstest]
#[tokio::test]
async fn a_planned_local_participant_receives_only_the_confirmed_result(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let task = |id: &str, deliverable: &str, dependencies: Value| {
		json!({
			"operation":"append",
			"task":{"id":id,"deliverable":deliverable,"completion_criteria":"Cite the signed report.",
				"topology":document(),"dependencies":dependencies}
		})
	};
	let original = "The signed version reports 120 yen.";
	let sibling = "The unshared version reports 900 yen.";
	let first = json!({"revision":0,"operations":[task("source", sibling, json!([]))]});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Verify the signed amount."})),
			call("task_plan_apply", json!({"document":first.to_string()})),
		],
	)
	.await;
	script_plan_participant(&scenario, original, Some("signed report"));
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	let result = loop {
		let card = scenario.card().await;
		if let Some(result) = card["task_plan"]["results"].get(0) {
			break result.clone();
		}
		assert!(tokio::time::Instant::now() < deadline, "{card}");
		tick(&worker).await;
	};
	let selected: Uuid = serde_json::from_value(result["version"].clone()).unwrap();
	let source: Uuid = serde_json::from_value(result["thread"].clone()).unwrap();
	let store = &scenario.runtime.store;
	let unshared: Uuid =
		sqlx::query_scalar("SELECT id FROM messages WHERE thread_id = $1 AND content LIKE $2")
			.bind(source)
			.bind(format!("%{sibling}%"))
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
	let verify = task(
		"verify",
		"Verify the signed amount.",
		json!([{"producer":"source","result":"signed report",
			"confirmed_by":{"exit_point":"worker"},"version":selected}]),
	);
	let second = json!({"revision":1,"operations":[verify]});
	scenario.responses.lock().unwrap().push_back(call(
		"task_plan_apply",
		json!({"document":second.to_string()}),
	));
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	let card: Uuid = loop {
		let card = scenario.card().await;
		if let Some(id) = card["task_plan"]["cards"].get("verify") {
			break serde_json::from_value(id.clone()).unwrap();
		}
		assert!(tokio::time::Instant::now() < deadline, "{card}");
		tick(&worker).await;
	};
	let receiver: Uuid = sqlx::query_scalar(
		"SELECT r.id FROM task_executions r JOIN threads t ON t.id = r.thread_id WHERE t.card_thread_id = $1",
	)
	.bind(card)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	let bound: Vec<Uuid> = sqlx::query_scalar(
		"SELECT message_id FROM run_inputs WHERE run_id = $1 AND message_id IN ($2, $3)",
	)
	.bind(receiver)
	.bind(selected)
	.bind(unshared)
	.fetch_all(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(bound, [selected]);
}

/// #1271 decision 16 and #1272: while work is handed over, a person writing
/// in the Thread wakes the Conductor exactly once. The hand-over stays out, so
/// the Conductor sleeps again until it returns, and the return still carries
/// the Participant's answer. An Agent-only team needs no approval, so the
/// hand-over starts right after the Topology is applied.
#[rstest::rstest]
#[tokio::test]
async fn a_person_writing_during_a_handoff_wakes_the_conductor_once(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = document();
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"work_handoff",
				json!({"instruction":"Check the report for errors.","question":null}),
			),
			// The Participant parks on a question, so only the Conductor can run next.
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which edition?"}),
			),
			say("The team is still checking; dates are included."),
			call("work_return", json!({"content":"No errors found."})),
			say("The participant checked the report and found no errors."),
			say(r#"{"verdict":"met","reason":"The final answer includes the result."}"#),
		],
	)
	.await;
	let handed = scenario.advance_until(|r| r.recovery.team_wait).await;
	let child = handed.recovery.team_tasks[0];
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..50 {
		if scenario.card().await["participants"][0]["open_questions"] == 1 {
			break;
		}
		tick(&worker).await;
	}
	assert_eq!(
		scenario.card().await["participants"][0]["open_questions"],
		1
	);
	let before = scenario.attempts().await;
	let sent = scenario.requests.lock().unwrap().len();

	scenario.followup("Please also check the dates.").await;
	for _ in 0..50 {
		if scenario.attempts().await > before {
			break;
		}
		tick(&worker).await;
	}
	// Extra turns of the worker must not wake the Conductor again.
	for _ in 0..5 {
		tick(&worker).await;
	}
	let later: Vec<String> = scenario.requests.lock().unwrap()[sent..]
		.iter()
		.map(|request| {
			let messages = request["messages"].as_array().cloned().unwrap_or_default();
			let tail: String = messages
				.iter()
				.rev()
				.take(2)
				.map(Value::to_string)
				.collect::<Vec<_>>()
				.join(" | ");
			tail.chars().take(600).collect()
		})
		.collect();
	assert_eq!(
		scenario.attempts().await,
		before + 1,
		"The person's message woke the Conductor other than once: {later:#?}"
	);
	let run = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		run.phase(),
		RunPhase::Waiting,
		"The Conductor stopped waiting for the Participant it still has at work"
	);
	let replies: Vec<String> = sqlx::query_scalar(
		"SELECT idempotency_key FROM messages WHERE thread_id = $1 AND run_id = $2 AND content = $3",
	)
	.bind(scenario.thread)
	.bind(run.id)
	.bind("The team is still checking; dates are included.")
	.fetch_all(scenario.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(replies.len(), 1, "{replies:?}");
	assert!(replies[0].starts_with(&format!("{}:", run.id)) && replies[0].ends_with(":output"));
	let inputs: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM authorization_run_inputs i JOIN messages m ON m.id = i.resource_id \
		 WHERE i.run_id = $1 AND i.resource_kind = 'message' AND m.thread_id = $2 AND m.content = $3",
	)
	.bind(run.id)
	.bind(scenario.thread)
	.bind("Please also check the dates.")
	.fetch_one(scenario.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		inputs, 1,
		"the reply must depend on the waking human message"
	);
	let open = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.task(outside, &TEST_FIXTURE, child)
			.await
	})
	.await
	.unwrap();
	assert!(!open.status.is_terminal(), "{:?}", open.status);

	let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let question: Uuid = sqlx::query_scalar(
		"SELECT pending_human_request_id FROM task_executions
         WHERE task_id = $1 AND pending_human_request_id IS NOT NULL",
	)
	.bind(child)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let (status, body) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/human-requests/{question}/answer"),
		json!({"edition":"current"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	scenario.until(RunPhase::Completed).await;
	let returned = scenario.requests.lock().unwrap().iter().any(|request| {
		let messages = request["messages"].to_string();
		messages.contains("No errors found.")
	});
	assert!(
		returned,
		"The hand-over's answer did not reach the Conductor"
	);
}

/// A star with the one link the Graph View shows between its hub and spoke.
fn star_with_link() -> Value {
	let mut doc = document();
	let mut helper = doc["participants"][0].clone();
	helper["id"] = json!("helper");
	doc["participants"].as_array_mut().unwrap().push(helper);
	doc["threads"] = json!([{"id":"exchange","participants":["worker","helper"],
		"writers":["worker","helper"],"ask":[["worker","helper"]],"pass":[],"why":"standard"}]);
	doc
}

/// The same two Participants as two independent parts, with no link between them.
fn parallel_without_link() -> Value {
	let mut doc = document();
	let mut helper = doc["participants"][0].clone();
	helper["id"] = json!("helper");
	doc["participants"].as_array_mut().unwrap().push(helper);
	doc["entry_points"] = json!(["worker", "helper"]);
	doc["exit_points"] = json!(["worker", "helper"]);
	doc["why_entry_exit"] = json!("Both independent checks return");
	doc
}

#[rstest::rstest]
#[tokio::test]
async fn a_nested_thread_dropped_by_an_update_becomes_read_only(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let linked = star_with_link();
	let unlinked = parallel_without_link();
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":linked.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
		],
	)
	.await;
	scenario.advance_until(|r| r.recovery.team_wait).await;
	let (status, posted) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology/requests", scenario.thread),
		json!({"expected_revision":1,"document":unlinked,"changes":[],
			"reason":"The two checks are independent.","summary":"Drop the link between them."}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	scenario.responses.lock().unwrap().extend([
		call(
			"thread_read",
			json!({"kind":"message","id":posted["message_id"]}),
		),
		call(
			"topology_apply",
			json!({"document":unlinked.to_string(),"revision":1,"request":posted["message_id"]}),
		),
		call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"The link is gone; continue?"}),
		),
	]);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	for _ in 0..200 {
		if scenario.card().await["topology"]["revision"] == 2 {
			break;
		}
		tick(&worker).await;
	}
	assert_eq!(
		scenario.card().await["thread_ids"],
		json!({}),
		"a dropped link is no longer part of the Card"
	);
	let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let (dropped, closed): (Uuid, Option<chrono::DateTime<Utc>>) = sqlx::query_as(
		"SELECT id, closed_at FROM threads WHERE card_thread_id = $1 AND title = 'exchange'",
	)
	.bind(scenario.thread)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert!(closed.is_some(), "the dropped Thread is stored as closed");
	let (status, view) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{dropped}/topology"),
	)
	.await;
	assert_eq!(status, 200, "{view}");
	assert_eq!(
		view["can_write"], false,
		"the stored Thread must be read-only"
	);
	let (status, refused) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{dropped}/channel-messages"),
		json!({"content":"One more check.","idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 409, "{refused}");
	assert!(
		refused.to_string().contains("read-only"),
		"a write to a dropped nested Thread is refused: {refused}"
	);
	// The dropped Thread shares its Card's archive and deletion (decision 6).
	let mut tx = scenario
		.runtime
		.store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			scenario.thread,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("closed_at"),
					reinhardt::query::Expr::cust("now() - interval '32 days'"),
				)
				.and_where(
					reinhardt::query::Expr::col("id")
						.eq(reinhardt::query::Expr::value(scenario.thread)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::apps::workspaces::services::thread_retention::sweep(
			outside,
			&scenario.runtime.store,
		)
		.await
	}))
	.await
	.unwrap();
	let mut tx = begin_fixture_deployment(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let archived: Vec<(Uuid, Option<chrono::DateTime<Utc>>)> =
		sqlx::query_as("SELECT id, archived_at FROM threads WHERE id IN ($1, $2)")
			.bind(scenario.thread)
			.bind(dropped)
			.fetch_all(&mut *tx)
			.await
			.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(archived.len(), 2, "{archived:?}");
	let parent = archived
		.iter()
		.find(|(id, _)| *id == scenario.thread)
		.unwrap()
		.1;
	assert!(parent.is_some(), "the closed Card is archived");
	assert!(
		archived.iter().all(|(_, at)| *at == parent),
		"the nested Thread archives with its Card: {archived:?}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn an_update_from_a_stale_revision_is_refused(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let document = document();
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":document.to_string()})),
			call(
				"topology_apply",
				json!({"document":document.to_string(),"revision":0}),
			),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"The stale edit was refused; continue?"}),
			),
		],
	)
	.await;
	scenario.until(RunPhase::Waiting).await;
	assert_eq!(scenario.card().await["topology"]["revision"], 1);
	assert!(
		scenario
			.requests
			.lock()
			.unwrap()
			.iter()
			.any(|request| request
				.to_string()
				.contains("The Topology revision changed.")),
		"the Conductor must see the stale-revision refusal"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn topology_migration_records_one_revision_across_retries(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let mut next = document();
	next["participants"][0]["why"] = json!("Review the revised source.");
	let change = json!({
		"revision":1, "document":next.to_string(),
		"migration":{"id":"review-again","reason":"Keep the reviewer.",
			"evidence":"The requester supplied a new draft.","mappings":[]}
	});
	let mut conflict = change.clone();
	conflict["migration"]["reason"] = json!("Changed under the same id.");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":document().to_string()})),
			call(
				"topology_check",
				json!({"document":next.to_string(),"migration":change["migration"]}),
			),
			call("topology_apply", change.clone()),
			call("topology_apply", change),
			call("topology_apply", conflict),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Which chapter is next?"}),
			),
		],
	)
	.await;
	let run = scenario.until(RunPhase::Waiting).await;
	let card = scenario.card().await;
	assert_eq!(
		card["topology"]["revision"],
		2,
		"{:?}",
		root_tool_result(&run, "topology_apply")
	);
	let migrations = card["migrations"]
		.as_array()
		.expect("Card migration history");
	assert_eq!(migrations.len(), 1);
	assert_eq!(migrations[0]["id"], "review-again");
	assert_eq!(migrations[0]["from_revision"], 1);
	assert_eq!(migrations[0]["to_revision"], 2);
	assert!(
		scenario
			.requests
			.lock()
			.unwrap()
			.iter()
			.any(|r| r.to_string().contains("different submission"))
	);
}

/// A saved two-participant team (`worker` and `reviewer`, both Entry Points)
/// approved on the Node, with a provider that fails any model request.
struct SavedTeam {
	runtime: Federation,
	app: common::TestApplication,
	token: String,
	origin: Uuid,
	reference: Value,
	document: Value,
	requests: Arc<Mutex<Vec<Value>>>,
	_provider: TestServerGuard,
}

async fn saved_team(fixture: &common::ApplicationFixture) -> SavedTeam {
	let mut document = document();
	let mut second = document["participants"][0].clone();
	second["id"] = json!("reviewer");
	document["participants"]
		.as_array_mut()
		.unwrap()
		.push(second);
	document["entry_points"] = json!(["worker", "reviewer"]);
	document["exit_points"] = document["entry_points"].clone();
	saved_team_of(&fixture.application, document).await
}

/// As [`saved_team`], with another saved team on `app`.
async fn saved_team_of(app: &common::TestApplication, duty_document: Value) -> SavedTeam {
	let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
	let capture = requests.clone();
	let router = StubRouter::new()
		.route(
			"/v1/chat/completions",
			http::Method::POST,
			upstream_fixtures::reply(move |request: reinhardt::Request| {
				capture.lock().unwrap().push(request.json().unwrap());
				async move { reinhardt::Response::internal_server_error() }
			}),
		)
		.into_server_router();
	let provider = upstream_fixtures::upstream(Arc::new(router)).await;
	let runtime = Federation::inject(&app.context).await.unwrap();
	let app = app.clone();
	let (_, token, origin_task) = common::bootstrap(&runtime, &app, &provider.url).await;
	let origin = aidash_server::database::test_root(async |outside| {
		runtime
			.store
			.task(outside, &TEST_FIXTURE, origin_task)
			.await
	})
	.await
	.unwrap()
	.thread_id;
	let reference = json!({"id":"duty-team","version":"1.0.0"});
	let node = NodeAddress::derived(runtime.config.deployment.as_str(), "acme");
	let team: aidash_domain::topology::Topology =
		serde_json::from_value(duty_document.clone()).unwrap();
	let playbook = aidash_domain::playbook::Playbook::from_topology(&team, "Two checks");
	let entry = json!({"id":"duty-team","version":"1.0.0","kind":"playbook",
		"name":{"en":"Duty team"},"description":{"en":"Two checks"},"config":playbook});
	let (status, registered) = common::post(&app, &token, "/api/registry", entry).await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = common::post(
		&app,
		&token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":node.node,"approvals":[{"entry":reference,"expected_revision":0,"enabled":true}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	SavedTeam {
		runtime,
		app,
		token,
		origin,
		reference,
		document: duty_document,
		requests,
		_provider: provider,
	}
}

impl SavedTeam {
	/// Creates a Duty on the saved team. `extra` keys replace or add to the
	/// create body; a Watcher or Router replaces the interval trigger.
	async fn duty(&self, extra: Value) -> Uuid {
		let mut body = json!({"title":"Duty team","mission":"Check the report.","procedure":"Read the report.",
			"goal":"Check the report.","agent":{"id":"research","version":"1.0.0"},
			"trigger":{"kind":"interval","every_seconds":3600}});
		for (key, value) in extra.as_object().unwrap() {
			body[key] = value.clone();
		}
		if body.get("watcher").is_some() || body.get("router").is_some() {
			body.as_object_mut().unwrap().remove("trigger");
		}
		let (status, duty) = common::post(
			&self.app,
			&self.token,
			&format!("/api/threads/{}/duties", self.origin),
			body,
		)
		.await;
		assert_eq!(status, 200, "{duty}");
		let id: Uuid = serde_json::from_value(duty["id"].clone()).unwrap();
		let (status, updated) = common::request(
			&self.app,
			&self.token,
			"PATCH",
			&format!("/api/duties/{id}"),
			json!({"playbook":self.reference,
				"task_model":{"model":{"id":"model","version":"1.0.0"}}}),
		)
		.await;
		assert_eq!(status, 200, "{updated}");
		assert!(updated["agent"].is_null());
		id
	}

	async fn make_due(&self, duty: Uuid) {
		let due = Utc::now() - Span::seconds(90);
		sqlx::query(
			"UPDATE duties SET anchor = $1 - interval '1 day', next_scheduled_at = $1, next_fire_at = $1 WHERE id = $2",
		)
		.bind(due)
		.bind(duty)
		.execute(self.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	}

	/// The Conductor Run of a Task.
	async fn run_of(&self, task: Uuid) -> Run {
		let run_id: Uuid = sqlx::query_scalar("SELECT id FROM task_executions WHERE task_id = $1")
			.bind(task)
			.fetch_one(self.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		aidash_server::database::test_root(async |outside| {
			self.runtime.store.run(outside, &TEST_FIXTURE, run_id).await
		})
		.await
		.unwrap()
	}

	async fn thread_of_task(&self, task: Uuid) -> Uuid {
		aidash_server::database::test_root(async |outside| {
			self.runtime.store.task(outside, &TEST_FIXTURE, task).await
		})
		.await
		.unwrap()
		.thread_id
	}

	/// The approval mode a Thread holds, if any.
	async fn mode(&self, thread: Uuid) -> Option<String> {
		sqlx::query_scalar("SELECT mode FROM identity_thread_approval_modes WHERE thread_id = $1")
			.bind(thread)
			.fetch_optional(self.runtime.store.pool.fixture_driver())
			.await
			.unwrap()
	}

	/// The team-notice inputs one member Task's Run holds.
	async fn notices(&self, task: Uuid) -> usize {
		let runs = aidash_server::database::test_root(async |outside| {
			self.runtime.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		let member = runs.iter().find(|run| run.task_id == task).unwrap();
		test_root(async |outside| {
			self.runtime
				.store
				.run_inputs(outside, &TEST_FIXTURE, member.id)
				.await
		})
		.await
		.unwrap()
		.iter()
		.filter(|input| input.idempotency_key.starts_with("team-notice:"))
		.count()
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_duty_trigger_opens_its_playbook_without_a_start_conductor_call(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let (runtime, origin) = (&team.runtime, team.origin);
	let id = team.duty(json!({})).await;
	team.make_due(id).await;
	let started = test_root(async |outside| pass(outside, runtime, Utc::now()).await)
		.await
		.unwrap();
	assert_eq!(started.started.len(), 1, "{started:?}");
	let task = aidash_server::database::test_root(async |outside| {
		runtime
			.store
			.task(outside, &TEST_FIXTURE, started.started[0])
			.await
	})
	.await
	.unwrap();
	// A Duty's invocation Goal prefers its procedure when one is set.
	assert_eq!(task.goal.as_deref(), Some("Read the report."));
	let run = team.run_of(started.started[0]).await;
	assert_ne!(run.thread_id, origin, "the Duty opens its own Card");
	assert_eq!(run.agent_id, aidash_domain::tool::conductor::ID);
	assert_eq!(run.step, 0, "the saved Topology skips the design turn");
	assert_eq!(run.phase(), RunPhase::Waiting);
	assert!(run.recovery.team_wait);
	assert_eq!(run.recovery.team_tasks.len(), 2);
	assert!(
		team.requests.lock().unwrap().is_empty(),
		"starting a Duty's saved Topology makes no Conductor model call"
	);
	let (status, card) = common::get(
		&team.app,
		&team.token,
		&format!("/api/threads/{}/topology", run.thread_id),
	)
	.await;
	assert_eq!(status, 200, "{card}");
	assert_eq!(
		card["topology"]["document"]["entry_points"],
		team.document["entry_points"]
	);
}

/// #1298: a Duty's approval mode reaches the Thread of every member Task of
/// its saved team, not only the Duty's own Thread.
#[rstest::rstest]
#[tokio::test]
async fn a_duty_sets_its_approval_mode_on_every_member_thread_of_a_saved_team(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let moded = team
		.duty(json!({"title":"Moded team","approval_mode":"dont_ask"}))
		.await;
	team.make_due(moded).await;
	let started = test_root(async |outside| pass(outside, &team.runtime, Utc::now()).await)
		.await
		.unwrap();
	assert_eq!(started.started.len(), 1, "{started:?}");
	let run = team.run_of(started.started[0]).await;
	assert_eq!(run.recovery.team_tasks.len(), 2);
	assert_eq!(team.mode(run.thread_id).await.as_deref(), Some("dont_ask"));
	for member in &run.recovery.team_tasks {
		let thread = team.thread_of_task(*member).await;
		assert_ne!(thread, run.thread_id, "a member works in its own Thread");
		assert_eq!(
			team.mode(thread).await.as_deref(),
			Some("dont_ask"),
			"member Task {member}"
		);
	}

	// Negative control: a Duty without a mode leaves its member Threads alone.
	let plain = team.duty(json!({"title":"Plain team"})).await;
	team.make_due(plain).await;
	let started = test_root(async |outside| pass(outside, &team.runtime, Utc::now()).await)
		.await
		.unwrap();
	assert_eq!(started.started.len(), 1, "{started:?}");
	let run = team.run_of(started.started[0]).await;
	assert_eq!(run.recovery.team_tasks.len(), 2);
	assert_eq!(team.mode(run.thread_id).await, None);
	for member in &run.recovery.team_tasks {
		let thread = team.thread_of_task(*member).await;
		assert_eq!(team.mode(thread).await, None, "member Task {member}");
	}
}

async fn enable_duty_webhooks(app: &common::TestApplication) {
	let mut runtime = Federation::inject(&app.context).await.unwrap();
	common::configure_webhook_store(&mut runtime).await;
	app.context.set_singleton(runtime);
}

/// Sends a signed webhook body to the trigger's URL.
async fn send_event(
	app: &common::TestApplication,
	url: &str,
	secret: &str,
	body: &[u8],
) -> (u16, Value) {
	use hmac::{Hmac, Mac};
	let path = url
		.find("/hooks/duties/")
		.map(|start| &url[start..])
		.expect("a webhook URL");
	let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
	mac.update(body);
	let tag: String = mac
		.finalize()
		.into_bytes()
		.iter()
		.map(|byte| format!("{byte:02x}"))
		.collect();
	let response = app
		.api_http
		.request("POST".parse().unwrap(), path)
		.header("X-Hub-Signature-256", format!("sha256={tag}"))
		.body(bytes::Bytes::copy_from_slice(body))
		.send()
		.await
		.unwrap();
	let status = response.status_code();
	let value = serde_json::from_slice(response.body()).unwrap_or(Value::Null);
	(status, value)
}

/// #1298: a Router or Watcher on a saved team starts exactly one script
/// invocation and one notice to its dedicated local Task, with no model call.
#[rstest::rstest]
#[case::watcher("watcher")]
#[case::router("router")]
#[tokio::test]
async fn a_watcher_or_router_on_a_saved_team_dispatches_exactly_once(
	#[case] role: &str,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	if role == "router" {
		enable_duty_webhooks(&fixture.application).await;
	}
	let team = saved_team(&fixture).await;
	let driver = team.runtime.store.pool.fixture_driver();
	let script = json!({"language":"python","source":"print('[]')"});
	let id = if role == "watcher" {
		let id = team
			.duty(json!({"watcher":{"script":script,"every_seconds":60}}))
			.await;
		let first = test_root(async |outside| pass(outside, &team.runtime, Utc::now()).await)
			.await
			.unwrap();
		assert_eq!(first.watchers_started.len(), 1, "{first:?}");
		sqlx::query("UPDATE duties SET watcher_next_at = now() - interval '1 min' WHERE id = $1")
			.bind(id)
			.execute(driver)
			.await
			.unwrap();
		let again = test_root(async |outside| pass(outside, &team.runtime, Utc::now()).await)
			.await
			.unwrap();
		assert!(again.watchers_started.is_empty(), "{again:?}");
		assert_eq!(
			scripts_of(&team, id, role).await,
			vec![first.watchers_started[0]]
		);
		id
	} else {
		let id = team.duty(json!({"router":script})).await;
		let (status, trigger) = common::post(
			&team.app,
			&team.token,
			&format!("/api/duties/{id}/triggers"),
			json!({"kind":"webhook"}),
		)
		.await;
		assert_eq!(status, 200, "{trigger}");
		let (status, receipt) = send_event(
			&team.app,
			trigger["url"].as_str().unwrap(),
			trigger["secret"].as_str().unwrap(),
			br#"{"check_run":{"conclusion":"failure","id":7}}"#,
		)
		.await;
		assert_eq!(status, 200, "{receipt}");
		assert_eq!(receipt["outcome"], "routing");
		id
	};
	let tasks = scripts_of(&team, id, role).await;
	assert_eq!(tasks.len(), 1, "one {role} invocation");
	let member = tasks[0];
	// Both saved seats are research Agents. Neither should execute a script.
	let script_run = team.run_of(member).await;
	assert_eq!(script_run.agent_id, "aidash.data-analyst");
	// Only the dedicated Task receives the notice.
	assert_eq!(team.notices(member).await, 1);
	let mut total = 0;
	for run in aidash_server::database::test_root(async |outside| {
		team.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	{
		total += test_root(async |outside| {
			team.runtime
				.store
				.run_inputs(outside, &TEST_FIXTURE, run.id)
				.await
		})
		.await
		.unwrap()
		.iter()
		.filter(|input| input.idempotency_key.starts_with("team-notice:"))
		.count();
	}
	assert_eq!(total, 1, "one notice for one script invocation");
	assert!(
		team.requests.lock().unwrap().is_empty(),
		"a script on a saved team makes no model call"
	);
}

/// The Tasks the Duty's script invocations of `role` started.
async fn scripts_of(team: &SavedTeam, duty: Uuid, role: &str) -> Vec<Uuid> {
	sqlx::query_scalar("SELECT task_id FROM duty_script_runs WHERE duty_id = $1 AND role = $2")
		.bind(duty)
		.bind(role)
		.fetch_all(team.runtime.store.pool.fixture_driver())
		.await
		.unwrap()
}

/// #1313: a nil Node question id is refused with a message the model can act
/// on, and an ordinary handoff still dispatches afterwards.
#[rstest::rstest]
#[tokio::test]
async fn work_handoff_with_a_nil_question_id_is_refused_but_ordinary_handoff_still_dispatches(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let nil = "00000000-0000-0000-0000-000000000000";
	let id = || Uuid::new_v4().to_string();
	let question = |task: &str, grant: &str, request: &str| json!({"task":task,"grant":grant,"request":request});
	let handoff = |question: Value| {
		call(
			"work_handoff",
			json!({"instruction":"Check the report.","question":question}),
		)
	};
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":document().to_string()})),
			handoff(question(nil, nil, nil)),
			handoff(question(&id(), nil, &id())),
			handoff(question(&id(), &id(), nil)),
			handoff(Value::Null),
		],
	)
	.await;
	let run = scenario.advance_until(|r| r.recovery.team_wait).await;
	let results: Vec<String> = run
		.context
		.events()
		.filter_map(|event| match event {
			aidash_domain::context::ContextEvent::Tool { call, result, .. }
				if call.name == "work_handoff" =>
			{
				Some(result.to_string())
			}
			_ => None,
		})
		.collect();
	// The ordinary handoff dispatches before its own Tool result is recorded,
	// so only the three refusals are certain to be in the context yet.
	assert!(results.len() >= 3, "{results:?}");
	for (result, field) in results.iter().zip(["task", "grant", "request"]) {
		assert!(
			result.contains("node_question_invalid") && result.contains(field),
			"{field}: {result}"
		);
	}
	if let Some(last) = results.get(3) {
		assert!(!last.contains("node_question_invalid"), "{last}");
	}
	// The model saw each refusal in the request that followed it.
	{
		let requests = scenario.requests.lock().unwrap();
		for index in [3, 4, 5] {
			assert!(
				requests[index]["messages"]
					.to_string()
					.contains("node_question_invalid"),
				"request {index}"
			);
		}
	}
	let card = scenario.card().await;
	assert_eq!(
		card["participants"][0]["current_work"]["id"],
		json!(run.recovery.team_tasks[0])
	);
	assert!(
		aidash_server::database::test_root(async |outside| scenario
			.runtime
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.iter()
		.all(|run| run.phase() != RunPhase::Failed),
		"no Run failed"
	);
}

/// #1313: real ChatGPT Subscription strict Responses transport through the
/// Conductor worker and live Entry Point / child Task. Observes strict
/// `required: ["instruction", "question"]` with nullable `question` on the
/// outgoing `/responses` request, returns the all-zero placeholder then
/// `question: null` via Responses SSE, verifies the typed `node_question_invalid`
/// error is delivered back in the next `/responses` `input`, and proves the
/// exact instruction reaches the live Entry Point child Task with no duplicate
/// dispatch.
#[rstest::rstest]
#[tokio::test]
async fn chatgpt_responses_work_handoff_recovers_from_placeholder_and_dispatches_once(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_application::{
		Error as AppError, Result as AppResult,
		plan_connections::{Authorization, ExchangeRequest, Issued, RefreshFailure, Service},
		provider_access::KeyMaterialReader,
		provider_credentials::Store as SecretStore,
		tenancy::TenancyScope,
	};
	use aidash_domain::plan_connections::{PlanModel, SCOPES};
	use aidash_server::apps::identity::{
		models::plan_connections::PlanConnection, repositories::plan_connections::NativeRepository,
	};
	use async_trait::async_trait;
	use reinhardt::db::orm::Model as _;
	use secrecy::{ExposeSecret, SecretString};
	use std::collections::BTreeMap;

	#[derive(Default)]
	struct MemoryPlanSecrets {
		versions: Mutex<BTreeMap<String, Vec<Option<String>>>>,
	}

	#[async_trait]
	impl SecretStore for MemoryPlanSecrets {
		fn resource(&self, id: Uuid) -> String {
			format!("memory/{id}")
		}
		fn plan_resource(&self, id: Uuid) -> String {
			format!("aidash-store/plan-connections/{id}")
		}
		async fn create(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &str,
			id: Uuid,
		) -> AppResult<()> {
			self.versions
				.lock()
				.unwrap()
				.insert(self.resource(id), vec![]);
			Ok(())
		}
		async fn create_plan(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &str,
			id: Uuid,
		) -> AppResult<()> {
			self.versions
				.lock()
				.unwrap()
				.insert(self.plan_resource(id), vec![]);
			Ok(())
		}
		async fn add_version(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &str,
			resource: &str,
			key: &SecretString,
		) -> AppResult<String> {
			let mut versions = self.versions.lock().unwrap();
			let entry = versions
				.get_mut(resource)
				.ok_or_else(|| AppError::NotFound("resource".into()))?;
			entry.push(Some(key.expose_secret().to_owned()));
			Ok(format!("{resource}/versions/{}", entry.len()))
		}
		async fn versions(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &str,
			resource: &str,
		) -> AppResult<Vec<String>> {
			let versions = self.versions.lock().unwrap();
			let entry = versions
				.get(resource)
				.ok_or_else(|| AppError::NotFound("resource".into()))?;
			Ok(entry
				.iter()
				.enumerate()
				.filter(|(_, value)| value.is_some())
				.map(|(n, _)| format!("{resource}/versions/{}", n + 1))
				.collect())
		}
		async fn disable(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &str,
			_: &str,
		) -> AppResult<()> {
			Ok(())
		}
		async fn destroy(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &str,
			version: &str,
		) -> AppResult<()> {
			let (resource, n) = version.rsplit_once("/versions/").unwrap();
			let n: usize = n.parse().unwrap();
			if let Some(entry) = self.versions.lock().unwrap().get_mut(resource) {
				entry[n - 1] = None;
			}
			Ok(())
		}
		async fn delete(
			&self,
			_: &mut aidash_application::OutsideTx,
			_: &str,
			resource: &str,
		) -> AppResult<()> {
			self.versions.lock().unwrap().remove(resource);
			Ok(())
		}
	}

	#[async_trait]
	impl KeyMaterialReader for MemoryPlanSecrets {
		async fn read(
			&self,
			_: &mut aidash_application::OutsideTx,
			tenant: &str,
			resource: &str,
			version: &str,
		) -> AppResult<SecretString> {
			self.read_isolated(tenant, resource, version).await
		}
		async fn read_isolated(
			&self,
			_: &str,
			resource: &str,
			version: &str,
		) -> AppResult<SecretString> {
			let (pinned, n) = version.rsplit_once("/versions/").unwrap();
			assert_eq!(pinned, resource);
			let n: usize = n.parse().unwrap();
			self.versions
				.lock()
				.unwrap()
				.get(resource)
				.and_then(|entry| entry.get(n - 1).cloned().flatten())
				.map(SecretString::from)
				.ok_or_else(|| AppError::NotFound("version".into()))
		}
	}

	#[derive(Default)]
	struct StaticPlanAuth;

	#[async_trait]
	impl Authorization for StaticPlanAuth {
		async fn exchange(&self, _: ExchangeRequest<'_>) -> AppResult<Issued> {
			unreachable!("fixture uses a pre-connected Plan Connection")
		}
		async fn verify_id_token(&self, _: &SecretString, _: &str, _: &str) -> AppResult<String> {
			Ok("chatgpt-account-handoff".into())
		}
		async fn refresh(
			&self,
			_: &str,
			_: &SecretString,
		) -> std::result::Result<Issued, RefreshFailure> {
			Ok(Issued {
				access_token: "plan-access-2".into(),
				refresh_token: "plan-refresh-2".into(),
				id_token: None,
				expires_in: 3600,
				scope: Some(SCOPES.into()),
				earliest_refresh_at: None,
			})
		}
		async fn revoke(&self, _: &str, _: &SecretString) -> AppResult<()> {
			Ok(())
		}
		async fn models(&self, _: &SecretString) -> AppResult<Vec<PlanModel>> {
			Ok(vec![])
		}
	}

	let instruction = "Verify Q4 revenue totals.";
	let nil = "00000000-0000-0000-0000-000000000000";
	let responses_script = Arc::new(Mutex::new(VecDeque::from([
		json!([{
			"type": "function_call",
			"call_id": "call_goal",
			"namespace": "aidash",
			"name": "goal_propose",
			"arguments": json!({"goal": "Check the report."}).to_string()
		}]),
		json!([{
			"type": "function_call",
			"call_id": "call_topo",
			"namespace": "aidash",
			"name": "topology_apply",
			"arguments": json!({"document": document().to_string()}).to_string()
		}]),
		json!([{
			"type": "function_call",
			"call_id": "call_placeholder",
			"namespace": "aidash",
			"name": "work_handoff",
			"arguments": json!({
				"instruction": instruction,
				"question": {"task": nil, "grant": nil, "request": nil}
			})
			.to_string()
		}]),
		json!([{
			"type": "function_call",
			"call_id": "call_dispatch",
			"namespace": "aidash",
			"name": "work_handoff",
			"arguments": json!({
				"instruction": instruction,
				"question": null
			})
			.to_string()
		}]),
		json!([{
			"type": "message",
			"content": [{"type": "output_text", "text": "Report verified."}]
		}]),
	])));
	let responses_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
	let participant_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
	let resp_cap = responses_requests.clone();
	let resp_replies = responses_script.clone();
	let part_cap = participant_requests.clone();
	let router = StubRouter::new()
		.route(
			"/responses",
			http::Method::POST,
			upstream_fixtures::reply(move |request: reinhardt::Request| {
				let body: Value = request.json().unwrap();
				resp_cap.lock().unwrap().push(body);
				let output = resp_replies.lock().unwrap().pop_front();
				async move {
					let Some(output) = output else {
						return reinhardt::Response::internal_server_error();
					};
					let completed = json!({
						"type": "response.completed",
						"response": {
							"status": "completed",
							"output": output,
							"usage": {"input_tokens": 10, "output_tokens": 5}
						}
					});
					reinhardt::Response::ok()
						.with_header("content-type", "text/event-stream")
						.with_body(format!("data: {completed}\n\n"))
				}
			}),
		)
		.route(
			"/v1/chat/completions",
			http::Method::POST,
			upstream_fixtures::reply(move |request: reinhardt::Request| {
				let body: Value = request.json().unwrap();
				part_cap.lock().unwrap().push(body);
				async move { provider_reply(say("Q4 revenue verified.")) }
			}),
		)
		.into_server_router();
	let provider = upstream_fixtures::upstream(Arc::new(router)).await;

	let mut runtime = Federation::inject(&fixture.application.context)
		.await
		.unwrap();
	let app = fixture.application.clone();
	let secrets = Arc::new(MemoryPlanSecrets::default());
	let plan_service = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: runtime.store.control_pool.clone(),
			node: runtime.store.deployment.to_string(),
		}),
		store: secrets.clone(),
		reader: secrets,
		authorization: Arc::new(StaticPlanAuth),
	});
	runtime.store.plan_connections = Some(plan_service.clone());
	runtime.registry = runtime.registry.clone().with_plan_connections(true);
	app.context.set_singleton(runtime.clone());

	let (policy, token) = common::bootstrap_subject(&runtime, &app, &provider.url).await;
	let mut bundle = serde_json::from_value(policy).unwrap();
	let node = NodeAddress::derived(runtime.config.deployment.as_str(), "acme");
	aidash_application::registry::system::install_subjects(&mut bundle, &node);
	common::replace_policy(&runtime.store, "acme", json!(bundle)).await;

	let _admin = common::BrowserMapping::new(&runtime, "acme", "alice").await;
	let identity_id = runtime
		.store
		.pool
		.atomic(&TenancyScope::tenant("acme").unwrap(), async |tx| {
			use aidash_server::apps::identity::models::DashboardMapping;
			let mapping = DashboardMapping::objects()
				.filter(DashboardMapping::field_tenant().eq("acme".to_owned()))
				.filter(DashboardMapping::field_subject().eq("alice".to_owned()))
				.first_with_db(tx)
				.await?
				.expect("alice dashboard mapping in acme");
			Ok(mapping.identity_id())
		})
		.await
		.unwrap();
	let connection_id = Uuid::now_v7();
	let resource = format!("aidash-store/plan-connections/{connection_id}");
	test_root(async |outside| {
		plan_service
			.store
			.create_plan(outside, "acme", connection_id)
			.await
	})
	.await
	.unwrap();
	let access_ver = test_root(async |outside| {
		plan_service
			.store
			.add_version(
				outside,
				"acme",
				&resource,
				&SecretString::from(
					json!({"access_token": "plan-access-1", "refresh_token": "plan-refresh-1"})
						.to_string(),
				),
			)
			.await
	})
	.await
	.unwrap();
	let now = Utc::now();
	let plan_record = PlanConnection::build()
		.id(connection_id)
		.tenant("acme")
		.subject("alice")
		.identity(identity_id)
		.provider("chatgpt")
		.client_id("app_test")
		.account("chatgpt-account-handoff")
		.secret_resource(resource)
		.pinned_version(Some(access_ver))
		.state("active")
		.access_expires_at(now + Span::hours(1))
		.earliest_refresh_at(Some(now + Span::hours(1)))
		.refresh_expires_at(now + Span::days(30))
		.connected_at(now)
		.refreshed_at(Some(now))
		.revision(1)
		.finish();
	runtime
		.store
		.pool
		.atomic(&TenancyScope::tenant("acme").unwrap(), async |tx| {
			PlanConnection::objects()
				.create_with_conn(tx, &plan_record)
				.await?;
			Ok(())
		})
		.await
		.unwrap();

	let model_id = format!("gpt-handoff-{}", Uuid::new_v4().simple());
	aidash_integrations::inference::responses::plan_endpoint_for_test::redirect(
		&model_id,
		&provider.url,
	);
	let model_ref = json!({"id": "chatgpt-conductor-model", "version": "1.0.0"});
	let model_entry = json!({
		"id": model_ref["id"],
		"version": model_ref["version"],
		"kind": "model",
		"name": {"en": "ChatGPT Responses model"},
		"description": {"en": "Strict Responses fixture model for #1313"},
		"config": {
			"provider": "chatgpt",
			"model_id": model_id,
			"endpoint": "https://api.openai.com/v1",
			"plan_connection": "chatgpt",
			"context_window": 128000,
			"provider_max_output_tokens": 4096,
			"modalities": ["text"],
			"cost": {}
		}
	});
	let tenant_name = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	crate::common::register_entry(
		&runtime.registry,
		&tenant_name,
		serde_json::from_value(model_entry).unwrap(),
	)
	.await;
	let (status, approved) = common::post(
		&app,
		&token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node": node.node, "approvals": [{"entry": model_ref, "expected_revision": 0, "enabled": true}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");

	let (status, opened) = common::post(
		&app,
		&token,
		"/api/threads",
		json!({
			"request": "Check the report.",
			"node": node.node,
			"task_model": {"model": model_ref}
		}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	assert_eq!(
		opened["delegation"]["agent_id"],
		aidash_domain::tool::conductor::ID
	);
	let thread: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
	let conductor_run_id =
		test_root(async |outside| runtime.store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
			.into_iter()
			.find(|r| r.thread_id == thread)
			.unwrap()
			.id;

	let worker = Harness {
		federation: runtime.clone(),
	};
	let mut dispatched_conductor = None;
	for _ in 0..60 {
		let current = test_root(async |outside| {
			runtime
				.store
				.run(outside, &TEST_FIXTURE, conductor_run_id)
				.await
		})
		.await
		.unwrap();
		assert!(
			!current.phase().is_terminal() || current.phase() == RunPhase::Completed,
			"{:?}: {:?}",
			current.phase(),
			current.causes
		);
		if !current.recovery.team_tasks.is_empty()
			&& !participant_requests.lock().unwrap().is_empty()
		{
			dispatched_conductor = Some(current);
			break;
		}
		tick(&worker).await;
	}
	let conductor = dispatched_conductor.expect("Conductor must dispatch child Task via Responses");
	assert_eq!(
		conductor.recovery.team_tasks.len(),
		1,
		"placeholder refusal followed by question:null must dispatch exactly one child Task"
	);
	let child_task_id = conductor.recovery.team_tasks[0];

	// 1. Verify outgoing strict Responses schema on the work_handoff turn (Turn 2)
	// and typed error delivery on the subsequent Responses turn (Turn 3).
	{
		let reqs = responses_requests.lock().unwrap();
		assert!(
			reqs.len() >= 4,
			"expected at least 4 /responses turns, got {}",
			reqs.len()
		);
		let work_handoff_tool = reqs[2]["tools"]
			.as_array()
			.into_iter()
			.flatten()
			.flat_map(|entry| {
				if let Some(nested) = entry["tools"].as_array() {
					nested.iter().collect::<Vec<_>>()
				} else {
					vec![entry]
				}
			})
			.find(|tool| tool["name"] == "work_handoff")
			.unwrap_or_else(|| {
				panic!(
					"work_handoff missing from Responses tools: {}",
					reqs[2]["tools"]
				)
			});
		assert_eq!(work_handoff_tool["strict"], true, "{work_handoff_tool}");
		assert_eq!(
			work_handoff_tool["parameters"]["required"],
			json!(["instruction", "question"]),
			"{work_handoff_tool}"
		);
		let question_schema = &work_handoff_tool["parameters"]["properties"]["question"];
		let allows_null = question_schema["anyOf"]
			.as_array()
			.is_some_and(|variants| variants.iter().any(|v| v == &json!({"type": "null"})))
			|| question_schema["type"]
				.as_array()
				.is_some_and(|types| types.iter().any(|t| t == "null"));
		assert!(
			allows_null,
			"strict Responses work_handoff question must be nullable: {question_schema}"
		);

		let refusal_output = reqs[3]["input"]
			.as_array()
			.into_iter()
			.flatten()
			.find(|item| {
				item["type"] == "function_call_output" && item["call_id"] == "call_placeholder"
			})
			.unwrap_or_else(|| {
				panic!(
					"placeholder refusal missing from next Responses input: {}",
					reqs[3]["input"]
				)
			});
		assert!(
			refusal_output["output"]
				.as_str()
				.is_some_and(|text| text.contains("node_question_invalid")),
			"typed node_question_invalid error must reach next Responses turn: {refusal_output}"
		);
	}

	// 2. Verify the exact instruction reached the live Entry Point / child Task
	// with zero duplicate dispatch and no failed Runs.
	let (status, card) =
		common::get(&app, &token, &format!("/api/threads/{thread}/topology")).await;
	assert_eq!(status, 200, "{card}");
	assert_eq!(
		card["participants"][0]["current_work"]["id"],
		json!(child_task_id)
	);
	{
		let part_reqs = participant_requests.lock().unwrap();
		assert_eq!(
			part_reqs.len(),
			1,
			"Entry Point must receive exactly one dispatch, not duplicates"
		);
		assert!(
			part_reqs[0].to_string().contains(instruction),
			"live Entry Point model request must receive exact handoff instruction: {}",
			part_reqs[0]
		);
	}
	assert!(
		test_root(async |outside| runtime.store.runs(outside, &TEST_FIXTURE).await)
			.await
			.unwrap()
			.iter()
			.all(|run| run.phase() != RunPhase::Failed),
		"no Run failed"
	);
	drop(provider);
}

/// A Task whose team is only a Work Queue keeps running until its items settle:
/// the queued seat has no `work` of its own, so an idle seat must not read as a
/// finished Task (#1395).
#[rstest::rstest]
#[tokio::test]
async fn a_queued_task_plan_entry_runs_until_its_items_settle(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::StepAuthority;

	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Summarize both chapters."})),
			call("task_plan_read", json!({})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Anything else to add?"}),
			),
		],
	)
	.await;
	// The Card Writer judges the plan wait below, which rests on the items alone.
	scenario.runtime.store.set_conductor_requests(true);
	let root = scenario.until(RunPhase::Waiting).await;
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let queued = json!({
		"participants": [
			{"id": "worker", "agent": "research@1.0.0", "why": "Summarizes one chapter"},
			{"id":"boundary","agent":"research@1.0.0","why":"The independent queue can also be fed by the surrounding team."}
		],
		"threads": [
			{"id":"queue-exit","participants":["worker","boundary"],"writers":["worker","boundary"],"ask":[],"pass":[["worker","boundary"]],"why":"Queue exit to the surrounding team."},
			{"id":"queue-entry","participants":["worker","boundary"],"writers":["worker","boundary"],"ask":[],"pass":[["boundary","worker"]],"back":[{"pair":["boundary","worker"],"rounds":1}],"why":"Queue input from the surrounding team."}
		],
		"load_balancing": [{
			"queue": "chapters",
			"members":["worker"],
			"source": {"items": ["ch-1", "ch-2"]},
			"scaling": {"mode": "dynamic"},
			"completion_criteria": "The chapter is summarized.",
			"why": "One child Task per chapter"
		}],
		"entry_points": ["worker"],
		"exit_points": ["worker"],
		"why_entry_exit": "Each chapter returns to the Conductor"
	});
	let plan = json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"chapters","deliverable":"Both chapter summaries","completion_criteria":"Each chapter is summarized.",
		"topology":queued,"dependencies":[]
	}}]});
	let applied = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":plan.to_string()}),
			"queued-plan",
		)
		.await
		.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
	// Waiting on the plan refreshes every entry from its team.
	let wait = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":"{\"revision\":1,\"operations\":[]}"}),
			"queued-plan-wait",
		)
		.await
		.unwrap();
	assert_eq!(wait["revision"], 1, "{wait}");
	let card = scenario.card().await;
	assert_eq!(
		card["task_plan"]["plan"]["entries"]["chapters"]["execution"], "running",
		"queued items are still open: {card}"
	);
	let team: Uuid =
		serde_json::from_value(card["task_plan"]["cards"]["chapters"].clone()).unwrap();
	let (status, team_card) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{team}/topology"),
	)
	.await;
	assert_eq!(status, 200, "{team_card}");
	let queue = &team_card["work_queues"][0];
	assert_eq!(queue["total"], 2, "{team_card}");
	assert_eq!(queue["completed"], 0, "{team_card}");
	// Only the boundary member's Task is tracked. Item results alone do
	// not wake the Conductor (#1418).
	let waited_on = wait["team_tasks"].as_array().unwrap();
	assert_eq!(waited_on.len(), 1, "{wait}");
	let items = queue["items"].as_array().unwrap();
	assert_eq!(items.len(), 2, "{queue}");
	for item in items {
		assert!(item["child_task_id"].is_string(), "{item}");
		assert!(!waited_on.contains(&item["child_task_id"]), "{wait}");
	}
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, board) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/nodes/{node}/kanban"),
	)
	.await;
	assert_eq!(status, 200, "{board}");
	let owner = board["your_turn"]["cards"]
		.as_array()
		.unwrap()
		.iter()
		.find(|candidate| candidate["thread_id"] == json!(scenario.thread))
		.expect("the requester still has a question");
	let total = owner["tasks_by_status"]
		.as_object()
		.unwrap()
		.values()
		.map(|count| count.as_u64().unwrap())
		.sum::<u64>();
	assert!(
		total >= 1 + items.len() as u64 + waited_on.len() as u64,
		"the Card includes its planned workers: {owner}"
	);
	let read = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_read",
			json!({}),
			"queued-plan-read",
		)
		.await
		.unwrap();
	assert!(read["now"].is_string(), "{read}");
	let activity = &read["activity"][0];
	assert_eq!(activity["task"], "chapters", "{read}");
	assert_eq!(activity["execution"], "running", "{read}");
	assert!(
		activity["started_seconds_ago"].as_i64().unwrap() >= 0,
		"{read}"
	);
	assert!(
		activity["last_change_seconds_ago"].as_i64().unwrap() >= 0,
		"{read}"
	);
	let progress = &activity["queue"];
	assert_eq!(progress["done"], 0, "{read}");
	assert_eq!(
		progress["running"].as_i64().unwrap() + progress["left"].as_i64().unwrap(),
		2,
		"{read}"
	);
}

/// `team_stop` reports the running work it discards (#1418 decision 7). A
/// Thread without a team of its own discards nothing.
#[rstest::rstest]
#[tokio::test]
async fn team_stop_lists_the_running_work_it_discards(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use aidash_server::authorization::services::execution::StepAuthority;

	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Summarize both chapters."})),
			call("task_plan_read", json!({})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Anything else to add?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let stopped = authority
		.team_stop(
			&scenario.runtime,
			&root,
			"Replace the team.",
			"stop-own-team",
		)
		.await
		.unwrap();
	assert_eq!(stopped["stopped"], true, "{stopped}");
	let discarded = &stopped["discarded"];
	assert_eq!(discarded["running_items"], 0, "{stopped}");
	assert_eq!(discarded["running_members"], 0, "{stopped}");
	assert!(discarded.get("started_seconds_ago").is_some(), "{stopped}");
}

/// A member that returns its work keeps waiting while its team may still ask
/// it again. When the team settles, the plan Task reads Finished and no member
/// Task is left RUNNING, so the Conductor's wait sees a COMPLETED event
/// (#1418 decision 5, ADR 0195).
#[rstest::rstest]
#[tokio::test]
async fn a_settled_team_completes_the_members_that_returned_their_work(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let plan = json!({"revision":0,"operations":[{
		"operation":"append",
		"task":{"id":"source","deliverable":"Report","completion_criteria":"Cite the report.",
			"topology":document(),"dependencies":[]}
	}]});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Report the amount."})),
			call("task_plan_apply", json!({"document":plan.to_string()})),
		],
	)
	.await;
	script_plan_participant(&scenario, "The amount is 120 yen.", None);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let store = &scenario.runtime.store;
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	let card: Uuid = loop {
		let thread = scenario.card().await;
		if thread["task_plan"]["plan"]["entries"]["source"]["execution"] == "finished"
			&& let Some(id) = thread["task_plan"]["cards"].get("source")
		{
			break serde_json::from_value(id.clone()).unwrap();
		}
		assert!(tokio::time::Instant::now() < deadline, "{thread}");
		tick(&worker).await;
	};
	loop {
		let open: Vec<String> = sqlx::query_scalar(
			"SELECT tk.status::text FROM tasks tk JOIN threads t ON t.id = tk.thread_id \
			 WHERE t.card_thread_id = $1 AND tk.status NOT IN ('COMPLETED','FAILED','CANCELLED','ABANDONED')",
		)
		.bind(card)
		.fetch_all(store.pool.fixture_driver())
		.await
		.unwrap();
		if open.is_empty() {
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the returned members did not finish their final turn: {open:?}"
		);
		tick(&worker).await;
	}
	let completed: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM tasks tk JOIN threads t ON t.id = tk.thread_id \
		 WHERE t.card_thread_id = $1 AND tk.status = 'COMPLETED'",
	)
	.bind(card)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(completed >= 1, "the member Task completed");
}

/// A one-Participant Topology runs as a team, so a Conductor can restart a
/// stopped worker by applying the same document again: the old Task ends
/// CANCELLED and a new Task takes the Participant's place (#1384 decision 11).
#[rstest::rstest]
#[case::designed_team(None)]
#[case::migrated_as_written(Some("0.1.5"))]
#[tokio::test]
async fn a_one_participant_topology_restarts_its_stopped_worker(
	#[case] pinned: Option<&str>,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let team = document();
	let mut script = vec![call("goal_propose", json!({"goal":"Check the report."}))];
	let start = if pinned.is_some() {
		// The migrated saved Topology is a single as-written Task. Proposing
		// the Goal already hands it to the worker.
		Start::Requester(team.clone())
	} else {
		script.extend([
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
		]);
		Start::Design
	};
	script.extend([
		call(
			"topology_apply",
			json!({"document":team.to_string(),"revision":1}),
		),
		call(
			"work_handoff",
			json!({"instruction":"Check the report again."}),
		),
		say("The worker checked the report."),
		say(r#"{"verdict":"met","reason":"The worker checked the report."}"#),
	]);
	let scenario = Scenario::start(&fixture, false, script, start).await;
	stop_recovery::script_restarting_worker(&scenario);
	if let Some(version) = pinned {
		scenario.pin_conductor(version).await;
	}
	let first = scenario.advance_until(|r| r.recovery.team_wait).await;
	let old_task = first.recovery.team_tasks[0];
	let store = &scenario.runtime.store;
	let old_run = aidash_server::database::test_root(async |outside| {
		store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == old_task)
	.unwrap();
	stop_recovery::wait_for_return(&scenario, old_task).await;
	let (status, stopped) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/executions/{}/control", old_run.id),
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{stopped}");
	scenario
		.followup("The worker stopped. Start it again.")
		.await;
	let second = scenario
		.advance_until(|r| r.recovery.team_wait && r.recovery.team_tasks != [old_task])
		.await;
	let new_task = second.recovery.team_tasks[0];
	assert_ne!(new_task, old_task);
	if let Some(version) = pinned {
		assert_eq!(second.agent_version, version);
		let card = scenario.card().await;
		assert_eq!(card["topology"]["revision"], 2, "{card}");
		let playbooks = &card["task_plan"]["playbooks"];
		assert_eq!(playbooks["use"], "as_written", "{card}");
		assert_eq!(playbooks["departures"], json!([]), "{card}");
	}
	let old = aidash_server::database::test_root(async |outside| {
		store.task(outside, &TEST_FIXTURE, old_task).await
	})
	.await
	.unwrap();
	assert_eq!(old.status, aidash_domain::TaskStatus::Cancelled);
	scenario.until(RunPhase::Completed).await;
	assert!(scenario.responses.lock().unwrap().is_empty());
}

/// Live (#1384): on a cluster with real Task Pods, a restarted one-Participant
/// worker continues in the stopped worker's Task Layer, so the file it wrote is
/// still there. Run with `--features capability-runtime-tests` and a runner
/// profile in `AIDASH_CAPABILITY_PROFILE`.
#[cfg(feature = "capability-runtime-tests")]
#[rstest::rstest]
#[tokio::test]
async fn a_restarted_worker_continues_in_the_stopped_workers_task_layer(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// The `research` fixture binds no Shell, so the worker is an Agent version
	// that binds it, registered as the Skill-author scenario does.
	let mut team = document();
	team["participants"][0]["agent"] = json!("shell-worker@1.0.0");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Keep a file across a restart."}),
			),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Write the file."})),
			call(
				"topology_apply",
				json!({"document":team.to_string(),"revision":1}),
			),
			call("work_handoff", json!({"instruction":"Read the file."})),
			say("The restarted worker found the file."),
			say(r#"{"verdict":"met","reason":"The file carried over."}"#),
		],
	)
	.await;
	// Catch-up turns must not consume either worker's shell command (#1425).
	stop_recovery::script_member_replies(
		&scenario,
		VecDeque::from([
			call(
				"shell",
				json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"command":"printf kept > carried.txt && sleep 600","background":true,"timeout_seconds":600}),
			),
			call("work_return", json!({"content":"The file is ready."})),
		]),
	);
	let store = &scenario.runtime.store;
	register_shell_worker(&scenario).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, spaces) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/scratch-spaces?node={node}"),
	)
	.await;
	assert_eq!(status, 200, "{spaces}");
	let space = spaces
		.as_array()
		.unwrap()
		.iter()
		.find(|space| space["is_default"] == true)
		.unwrap()
		.clone();
	let mut settings = space["settings"].clone();
	let capacity = aidash_domain::scratch::execution_pod::PodCapacity::default();
	// Room for a warm spare Pod beside the worker's, so the restarted worker's
	// Pod never waits on the pool; this checks the Layer, not capacity.
	settings["cpu_millis"] = json!(capacity.cpu_millis * 2);
	settings["memory_bytes"] = json!(capacity.memory_bytes * 2);
	settings["capacity_bytes"] = json!(capacity.storage_bytes * 2);
	let (status, saved) = common::request(
		&scenario.app,
		&scenario.token,
		"PUT",
		&format!(
			"/api/scratch-spaces/{}/settings",
			space["id"].as_str().unwrap()
		),
		json!({"revision":space["revision"],"settings":settings}),
	)
	.await;
	assert_eq!(status, 200, "{saved}");
	let (stop, receiver) = tokio::sync::watch::channel(false);
	let operations = tokio::spawn(aidash_server::capabilities::operations::run(
		store.clone(),
		receiver,
	));
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let pool = store.pool.fixture_driver();
	// Real Pods take minutes to start, longer than `advance_until` allows.
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(900);
	let first = loop {
		let run = aidash_server::database::test_root(async |outside| {
			store.run(outside, &TEST_FIXTURE, scenario.run).await
		})
		.await
		.unwrap();
		if run.recovery.team_wait {
			break run;
		}
		assert!(tokio::time::Instant::now() < deadline);
		tick(&worker).await;
	};
	let old_task = first.recovery.team_tasks[0];
	let old_run = aidash_server::database::test_root(async |outside| {
		store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == old_task)
	.unwrap();
	// Let the first worker start its command and write the file.
	loop {
		let state: Option<String> = sqlx::query_scalar(
			"SELECT state FROM core_operations WHERE run_id = $1 AND kind = 'shell'",
		)
		.bind(old_run.id)
		.fetch_optional(pool)
		.await
		.unwrap();
		if state.as_deref() == Some("running")
			&& aidash_server::database::test_root(async |outside| {
				store.run(outside, &TEST_FIXTURE, old_run.id).await
			})
			.await
			.unwrap()
			.recovery
			.team_wait
		{
			break;
		}
		if tokio::time::Instant::now() >= deadline {
			let run = aidash_server::database::test_root(async |outside| {
				store.run(outside, &TEST_FIXTURE, old_run.id).await
			})
			.await
			.unwrap();
			let last = run.context.events().rev().find_map(|event| match event {
				aidash_domain::context::ContextEvent::Tool { call, result, .. } => {
					Some((call.name.clone(), result.clone()))
				}
				_ => None,
			});
			panic!(
				"the first worker's command never ran: {state:?} {:?} {last:?} {:?}",
				run.phase(),
				run.causes
			);
		}
		tick(&worker).await;
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	}
	stop_recovery::wait_for_return(&scenario, old_task).await;
	tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	let layer: Uuid = sqlx::query_scalar("SELECT id FROM execution_task_layers WHERE task_id = $1")
		.bind(old_task)
		.fetch_one(pool)
		.await
		.unwrap();
	let (status, stopped) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/executions/{}/control", old_run.id),
		json!({"action":"cancel"}),
	)
	.await;
	assert_eq!(status, 200, "{stopped}");
	// The restart comes once the stopped worker's Pod has stopped, so its
	// Layer is handed over at rest.
	loop {
		let state: Option<String> =
			sqlx::query_scalar("SELECT state FROM execution_task_pods WHERE layer_id = $1")
				.bind(layer)
				.fetch_optional(pool)
				.await
				.unwrap();
		// No Pod holds the Layer once its Pod has gone back to the pool.
		if matches!(state.as_deref(), None | Some("stopped" | "lost")) {
			eprintln!("old worker's Pod ended: {state:?}");
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"the stopped worker's Pod never stopped: {state:?}"
		);
		// The worker must settle cancellation before operations can stop the
		// Pod. Further ticks can consume the restart script before the follow-up.
		if !aidash_server::database::test_root(async |outside| {
			store.run(outside, &TEST_FIXTURE, old_run.id).await
		})
		.await
		.unwrap()
		.phase()
		.is_terminal()
		{
			tick(&worker).await;
		}
		tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	}
	// Each replacement starts in its own Thread directory (ADR 0162).
	// Read the original file at the location the first worker wrote.
	let read_command = format!("cat /work/threads/{}/carried.txt", old_run.thread_id);
	stop_recovery::script_member_replies(
		&scenario,
		VecDeque::from([
			call(
				"shell",
				json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"command":read_command}),
			),
			call(
				"work_return",
				json!({"content":"The file was still there."}),
			),
		]),
	);
	scenario
		.followup("The worker stopped. Start it again.")
		.await;
	let mut successor = None;
	loop {
		let run = aidash_server::database::test_root(async |outside| {
			store.run(outside, &TEST_FIXTURE, scenario.run).await
		})
		.await
		.unwrap();
		if run.recovery.team_wait
			&& let [task] = run.recovery.team_tasks.as_slice()
			&& *task != old_task
		{
			successor = Some(*task);
		}
		if run.phase() == RunPhase::Completed {
			break;
		}
		assert!(
			!run.phase().is_terminal(),
			"{:?}: {:?}",
			run.phase(),
			run.causes
		);
		assert!(
			tokio::time::Instant::now() < deadline,
			"the restart never finished"
		);
		tick(&worker).await;
		tokio::time::sleep(std::time::Duration::from_millis(500)).await;
	}
	let successor = successor.expect("the Conductor handed work to a replacement Task");
	let old = aidash_server::database::test_root(async |outside| {
		store.task(outside, &TEST_FIXTURE, old_task).await
	})
	.await
	.unwrap();
	assert_eq!(old.status, aidash_domain::TaskStatus::Cancelled);
	// The worker returns as soon as its read starts; the read itself runs once
	// the new Task's Pod is placed on the handed-over Layer.
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
	let read = loop {
		let (state, input, result): (String, serde_json::Value, serde_json::Value) =
			aidash_server::database::native::query_as(
				&Query::select()
					.columns([("op", "state"), ("op", "input"), ("op", "result")])
					.from_as("core_operations", "op")
					.inner_join(
						"task_executions",
						Expr::col(("task_executions", "id")).equals(("op", "run_id")),
					)
					.and_where(Expr::col(("task_executions", "task_id")).eq(Expr::value(successor)))
					.and_where(Expr::col(("op", "kind")).eq("shell"))
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["state", "input", "result"])
			.fetch_one(store.pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap();
		assert_eq!(input["command"], read_command);
		if matches!(
			state.as_str(),
			"completed" | "failed" | "cancelled" | "uncertain"
		) {
			assert_eq!(state, "completed", "{result}");
			break result;
		}
		if tokio::time::Instant::now() >= deadline {
			let rows: Vec<(String,)> = sqlx::query_as(
				"SELECT row_to_json(x)::text FROM (
					SELECT 'checkpoint' AS kind, c.state, c.task_generation, c.pod_generation FROM execution_layer_checkpoints c WHERE c.layer_id = $1
					UNION ALL SELECT 'pod', p.state, NULL, p.generation FROM execution_task_pods p WHERE p.layer_id = $1
				) x",
			)
			.bind(layer)
			.fetch_all(pool)
			.await
			.unwrap();
			panic!("the restarted worker's read never ran: {state} {result} {rows:?}");
		}
		tick(&worker).await;
		tokio::time::sleep(std::time::Duration::from_secs(2)).await;
	};
	assert_eq!(read["exit_code"], 0, "{read}");
	let captured = base64::Engine::decode(
		&base64::engine::general_purpose::STANDARD,
		read["preview_bytes"].as_str().expect("retained Pod output"),
	)
	.unwrap();
	assert_eq!(
		captured, b"kept",
		"the restarted worker must read the original file"
	);
	// ADR 0217 §7. Before release the successor owns the original Layer.
	// After release its new Layer must refer to the stopped Task's saved tree.
	use reinhardt::query::{Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let inherited: Uuid = aidash_server::database::native::query_scalar(
		&Query::select()
			.column(("current", "id"))
			.from_as("execution_task_layers", "current")
			.left_join(
				reinhardt::query::TableRef::table_alias("execution_task_layer_sources", "source"),
				Expr::col(("source", "task_id")).equals(("current", "task_id")),
			)
			.left_join(
				reinhardt::query::TableRef::table_alias("execution_task_layers", "previous"),
				Expr::col(("previous", "task_id")).equals(("source", "source_task_id")),
			)
			.and_where(Expr::col(("current", "task_id")).eq(Expr::value(successor)))
			.and_where(
				Expr::col(("current", "id"))
					.eq(Expr::value(layer))
					.or(Expr::col(("previous", "id"))
						.eq(Expr::value(layer))
						.and(Expr::col(("previous", "task_id")).eq(Expr::value(old_task)))
						.and(Expr::col(("previous", "state")).eq("released"))
						.and(Expr::col(("previous", "discarded")).eq(false))),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.expect("the replacement worker must own the original Layer or inherit its saved tree");
	eprintln!("restarted worker's Layer: {inherited}, original Layer: {layer}");
	stop.send(true).unwrap();
	operations.await.unwrap().unwrap();
}

/// Register `shell-worker@1.0.0`: the `research` fixture with Shell bound.
#[cfg(feature = "capability-runtime-tests")]
async fn register_shell_worker(scenario: &Scenario) {
	let f = &scenario.runtime;
	let address = NodeAddress::derived(f.config.deployment.as_str(), "acme");
	let mut policy: aidash_domain::policy::PolicyBundle =
		serde_json::from_value(common::policy(f.config.deployment.as_str())).unwrap();
	aidash_application::registry::system::install_subjects(&mut policy, &address);
	let mut policy = json!(policy);
	policy["subjects"][aidash_server::domain::qualified_agent(&address, "shell-worker", "1.0.0")] =
		json!({"kind":"agent","node":address.node});
	common::replace_policy(&f.store, "acme", policy).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut worker = crate::common::registry_entry(&f.registry, &tenant, "research", "1.0.0").await;
	worker.id = "shell-worker".into();
	worker.binding_normalization = None;
	// Shell comes with its poll and control operations: approve and bind the
	// Deployment's sandboxed bundles, as the Execution Pod fixture does.
	let validation = aidash_server::bootstrap::registry_validation_for(&f.store);
	let offered: Vec<_> = aidash_application::registry::system::packages::offered(
		&validation,
		&validation,
		f.config.deployment.as_str(),
	)
	.unwrap()
	.into_iter()
	.filter(|group| group.bundle.tags.iter().any(|tag| tag == "sandboxed"))
	.collect();
	let approvals: Vec<Value> = offered
		.iter()
		.flat_map(|group| std::iter::once(&group.bundle).chain(&group.operations))
		.map(|entry| json!({"entry":{"id":entry.id,"version":entry.version},"enabled":true,"expected_revision":0,"scope":"node"}))
		.collect();
	let (status, approved) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":address.node,"approvals":approvals}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	worker.config["bindings"] = json!(offered.iter().map(|group| json!({"kind":"bundle","target":{"registry_deployment":f.config.deployment,"id":group.bundle.id,"version":group.bundle.version},"narrow":{},"exposure":"eager"})).collect::<Vec<_>>());
	let entry = json!(worker);
	let (status, registered) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/registry",
		entry.clone(),
	)
	.await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":address.node,"approvals":[{"entry":{"id":entry["id"],"version":entry["version"]},"expected_revision":0,"enabled":true}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
}

/// Stopping a queued Task, or cancelling the Conductor Run that conducts it,
/// closes its Work Queue: no item stays pending or running and every item Run
/// is cancelled (#1408, #1396).
#[rstest::rstest]
#[case::card_stop(false)]
#[case::conductor_cancel(true)]
#[tokio::test]
async fn stopping_a_queued_task_closes_its_work_queue(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] cancel_conductor: bool,
) {
	use aidash_server::authorization::services::execution::StepAuthority;

	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Summarize both chapters."})),
			call("task_plan_read", json!({})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Anything else to add?"}),
			),
		],
	)
	.await;
	let root = scenario.until(RunPhase::Waiting).await;
	let authority =
		test_root(async |outside| StepAuthority::begin(outside, &scenario.runtime, &root).await)
			.await
			.unwrap();
	let queued = json!({
		"participants": [
			{"id": "worker", "agent": "research@1.0.0", "why": "Summarizes one chapter"},
			{"id":"boundary","agent":"research@1.0.0","why":"The independent queue can also be fed by the surrounding team."}
		],
		"threads": [
			{"id":"queue-exit","participants":["worker","boundary"],"writers":["worker","boundary"],"ask":[],"pass":[["worker","boundary"]],"why":"Queue exit to the surrounding team."},
			{"id":"queue-entry","participants":["worker","boundary"],"writers":["worker","boundary"],"ask":[],"pass":[["boundary","worker"]],"back":[{"pair":["boundary","worker"],"rounds":1}],"why":"Queue input from the surrounding team."}
		],
		"load_balancing": [{
			"queue": "chapters",
			"members":["worker"],
			"source": {"items": ["ch-1", "ch-2", "ch-3"]},
			"scaling": {"mode": "dynamic"},
			"completion_criteria": "The chapter is summarized.",
			"why": "One child Task per chapter"
		}],
		"entry_points": ["worker"],
		"exit_points": ["worker"],
		"why_entry_exit": "Each chapter returns to the Conductor"
	});
	let plan = json!({"revision":0,"operations":[{"operation":"append","task":{
		"id":"chapters","deliverable":"Every chapter summary","completion_criteria":"Each chapter is summarized.",
		"topology":queued,"dependencies":[]
	}}]});
	let applied = authority
		.task_plan_call(
			&scenario.runtime,
			&root,
			"task_plan_apply",
			json!({"document":plan.to_string()}),
			"queued-plan",
		)
		.await
		.unwrap();
	assert_eq!(applied["violations"], json!([]), "{applied}");
	if cancel_conductor {
		drop(authority);
		scenario
			.runtime
			.store
			.control(
				&TEST_FIXTURE,
				root.id,
				aidash_domain::RunControlAction::Cancel,
			)
			.await
			.unwrap();
	} else {
		let stop = json!({"revision":1,"operations":[
			{"operation":"stop","id":"chapters","reason":"The chapters were withdrawn."}
		]});
		let stopped = authority
			.task_plan_call(
				&scenario.runtime,
				&root,
				"task_plan_apply",
				json!({"document":stop.to_string()}),
				"stop-chapters",
			)
			.await
			.unwrap();
		assert_eq!(stopped["revision"], 2, "{stopped}");
		let read = authority
			.task_plan_call(
				&scenario.runtime,
				&root,
				"task_plan_read",
				json!({}),
				"read-stopped",
			)
			.await
			.unwrap();
		let entry = &read["plan"]["entries"]["chapters"];
		match entry["execution"].as_str() {
			Some("stopped") => {}
			// A stopping Task names the Runs it still waits for.
			Some("stopping") => assert!(entry["unended_runs"].is_array(), "{read}"),
			other => panic!("unexpected execution {other:?}: {read}"),
		}
	}
	let card = scenario.card().await;
	let team: Uuid =
		serde_json::from_value(card["task_plan"]["cards"]["chapters"].clone()).unwrap();
	let (status, team_card) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{team}/topology"),
	)
	.await;
	assert_eq!(status, 200, "{team_card}");
	let queue = &team_card["work_queues"][0];
	assert_eq!(queue["total"], 3, "{team_card}");
	assert_eq!(queue["pending"], 0, "{team_card}");
	assert_eq!(queue["running"], 0, "{team_card}");
	assert_eq!(queue["cancelled"], 3, "{team_card}");
	let items: Vec<Uuid> = queue["items"]
		.as_array()
		.unwrap()
		.iter()
		.filter_map(|item| item["child_task_id"].as_str())
		.map(|id| id.parse().unwrap())
		.collect();
	for task in items {
		let control: Option<String> =
			sqlx::query_scalar("SELECT control::text FROM task_executions WHERE task_id=$1")
				.bind(task)
				.fetch_optional(scenario.runtime.store.pool.fixture_driver())
				.await
				.unwrap();
		if let Some(control) = control {
			assert_eq!(control, "CANCELLED", "item Task {task}");
		}
	}
}

#[rstest::rstest]
#[tokio::test]
async fn conductor_followup_with_markdown_attachments_succeeds_after_catchup(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	let ready = scenario.until(RunPhase::Thinking).await;
	let limit =
		test_root(async |outside| scenario.runtime.run_message_limit(outside, &ready).await)
			.await
			.unwrap();

	let channel_path = format!("/api/threads/{}/channel-messages", scenario.thread);
	let filler_len = (limit / 4).saturating_sub(78);
	for index in 0..4 {
		let (status, posted) = common::post(
			&scenario.app,
			&scenario.token,
			&channel_path,
			json!({
				"content": format!("Batch {index}: {}", "a".repeat(filler_len)),
				"idempotency_key": Uuid::new_v4(),
			}),
		)
		.await;
		assert_eq!(status, 200, "{posted}");
	}
	let initial_inputs = test_root(async |outside| {
		scenario
			.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	assert_eq!(initial_inputs.len(), 4);
	let latest_seq = initial_inputs.last().unwrap().seq;

	// Before catch-up, a follow-up that exceeds remaining inline capacity fails.
	let (status, rejected) = common::post(
		&scenario.app,
		&scenario.token,
		&channel_path,
		json!({"content":"x".repeat(128),"idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 400, "{rejected}");
	assert!(
		rejected
			.to_string()
			.contains("run messages exceed the selected model's input limit"),
		"{rejected}"
	);

	// Seed a committed summary. Four inline messages still fit one page,
	// so a new Run would not enter catch-up without a prior summary.
	let worker = Uuid::new_v4();
	let mut leased = scenario
		.runtime
		.store
		.lease_run(worker, 30)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(leased.id, scenario.run);
	leased.context.run_message_summary = "Summary of the four original requests.".into();
	leased.context.run_message_summary_seq = latest_seq;
	leased.observed_input_seq = latest_seq;
	scenario
		.runtime
		.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::MessageSummarized,
		)
		.await
		.unwrap();

	let thread_str = scenario.thread.to_string();
	let md_files = [
		("one.md", b"# One\nFirst markdown attachment." as &[u8]),
		("two.md", b"# Two\nSecond markdown attachment."),
		("three.md", b"# Three\nThird markdown attachment."),
	];
	let mut attachment_ids = Vec::new();
	for (name, bytes) in md_files {
		let (status, attached) = common::tus_attach(
			&scenario.app,
			&scenario.token,
			&thread_str,
			name,
			"text/markdown",
			bytes,
		)
		.await;
		assert_eq!(status, 200, "{attached}");
		attachment_ids.push(attached["id"].as_str().unwrap().to_owned());
	}

	let followup_key = Uuid::new_v4();
	let followup_payload = json!({
		"content": "Please review these three Markdown attachments.",
		"idempotency_key": followup_key,
		"attachment_ids": attachment_ids,
	});
	let (status, posted) = common::post(
		&scenario.app,
		&scenario.token,
		&channel_path,
		followup_payload.clone(),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	let (status, replayed) = common::post(
		&scenario.app,
		&scenario.token,
		&channel_path,
		followup_payload,
	)
	.await;
	assert_eq!(status, 200, "{replayed}");
	assert_eq!(posted["message"]["id"], replayed["message"]["id"]);
	let followup_message_id: Uuid =
		serde_json::from_value(posted["message"]["id"].clone()).unwrap();

	for (att_id, (_, expected_bytes)) in attachment_ids.iter().zip(md_files.iter()) {
		let download = format!("/api/threads/{}/attachments/{att_id}", scenario.thread);
		let response = scenario
			.app
			.api_http
			.request(http::Method::GET, &download)
			.header("Authorization", format!("Bearer {}", scenario.token))
			.send()
			.await
			.unwrap();
		assert_eq!(response.status_code(), 200, "download {att_id}");
		assert_eq!(response.body().as_ref(), *expected_bytes);
	}

	// Oversized follow-ups still respect the model input limit.
	let (status, oversized) = common::post(
		&scenario.app,
		&scenario.token,
		&channel_path,
		json!({"content":"z".repeat(limit + 256),"idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 400, "{oversized}");
	assert!(
		oversized
			.to_string()
			.contains("run messages exceed the selected model's input limit"),
		"{oversized}"
	);

	let inputs_after_followup = test_root(async |outside| {
		scenario
			.runtime
			.store
			.run_inputs(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	assert_eq!(inputs_after_followup.len(), 5);
	for (before, after) in initial_inputs.iter().zip(inputs_after_followup.iter()) {
		assert_eq!(after.seq, before.seq);
		assert_eq!(after.idempotency_key, before.idempotency_key);
		assert_eq!(after.message_id, before.message_id);
		assert_eq!(after.reference_only, before.reference_only);
	}
	let followup_input = &inputs_after_followup[4];
	assert_eq!(followup_input.message_id, Some(followup_message_id));
	assert!(!followup_input.reference_only);
	let followup_seq = followup_input.seq;

	let read_log = Arc::new(Mutex::new(Vec::new()));
	let seen = read_log.clone();
	scenario.respond_with(move |body| {
		let context = common::captured_context(body);
		let snapshot = &context["snapshot"];
		if !snapshot["turn_instructions"]
			.to_string()
			.contains("Run-message catch-up")
		{
			// Catch-up saves the summary. The following ordinary inference
			// advances observed_input_seq after reading the referenced message.
			assert_eq!(
				snapshot["run_message_summary"],
				"The requester wants the three Markdown attachments reviewed."
			);
			return Some(call(
				"thread_read",
				json!({"kind":"message","id":followup_message_id}),
			));
		}
		let page = snapshot["run_messages"].as_array().unwrap();
		assert_eq!(page.len(), 1, "previously summarized inputs replayed");
		assert_eq!(page[0]["seq"], followup_seq);
		let mut seen = seen.lock().unwrap();
		if seen.is_empty() {
			let id = page[0]["record"]["id"].clone();
			assert_eq!(id, json!(followup_message_id));
			seen.push(id);
			return Some(call(
				"thread_read",
				json!({"kind":"message","id":followup_message_id}),
			));
		}
		Some(say(
			"The requester wants the three Markdown attachments reviewed.",
		))
	});
	let after_next_catchup = scenario
		.advance_until(|run| {
			run.observed_input_seq >= followup_seq
				&& run.context.run_message_summary_seq >= followup_seq
		})
		.await;
	assert_eq!(
		after_next_catchup.context.run_message_summary_seq,
		followup_seq
	);
	assert_eq!(after_next_catchup.observed_input_seq, followup_seq);
	assert_eq!(*read_log.lock().unwrap(), [json!(followup_message_id)]);
}
