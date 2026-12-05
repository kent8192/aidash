//! Real worker, local scripted provider, and authenticated Card APIs.
use crate::common::{self, upstream_fixtures};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::{Run, RunPhase, nodes::NodeAddress};
use aidash_server::{federation::Federation, harness::Harness};
use reinhardt::test::{fixtures::server::TestServerGuard, stub::StubRouter};
use serde_json::{Value, json};
use std::{
	collections::VecDeque,
	sync::{Arc, Mutex},
};
use uuid::Uuid;

enum Start {
	Design,
	Configurator,
	Requester(Value),
	Conductor(Value),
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
	_provider: TestServerGuard,
}

fn say(text: &str) -> Value {
	json!({"role":"assistant","content":text})
}

fn call(name: &str, args: Value) -> Value {
	json!({"role":"assistant","content":null,"tool_calls":[{
		"id":Uuid::new_v4().to_string(),"type":"function",
		"function":{"name":name,"arguments":args.to_string()}}]})
}

fn document(tools: &[&str]) -> Value {
	json!({"participants":[{"id":"worker","agent":"research@1.0.0","role":"Check the report","why":"standard","tools":tools}],
		"shape":{"one":"worker","why":"standard"},"threads":[],"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"standard"})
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
		use reinhardt::Injectable;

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
		let capture = requests.clone();
		let replies = responses.clone();
		let router = StubRouter::new().route("/v1/chat/completions", http::Method::POST,
			upstream_fixtures::reply(move |request: reinhardt::Request| {
				capture.lock().unwrap().push(request.json().unwrap());
				let response = replies.lock().unwrap().pop_front();
				async move {
					let Some(message) = response else { return reinhardt::Response::internal_server_error(); };
					let finish = if message["tool_calls"].is_array() {"tool_calls"} else {"stop"};
					reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":finish,"message":message}],"usage":{"prompt_tokens":12,"completion_tokens":5}})).unwrap()
				}
			})).into_server_router();
		let provider = upstream_fixtures::upstream(Arc::new(router)).await;
		let (mut policy, token) = common::bootstrap_subject(&runtime, &app, &provider.url).await;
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
		if let Start::Requester(doc) | Start::Conductor(doc) = &topology {
			let picked = matches!(topology, Start::Requester(_));
			let reference = json!({"id":"report-team","version":"1.0.0"});
			let entry = json!({"id":"report-team","version":"1.0.0","kind":"topology","name":{"en":"Review"},
				"description":{"en":"Check a report"},"config":doc});
			let (status, registered) = common::post(&app, &token, "/api/registry", entry).await;
			assert_eq!(status, 200, "{registered}");
			start["saved_topology"] = reference.clone();
			let (status, denied) = common::post(&app, &token, "/api/threads", start.clone()).await;
			assert_eq!(status, 403, "{denied}");
			let (status, approved) = common::post(&app,&token,"/api/authorization/acme/catalog/approvals",
				json!({"node":node.node,"approvals":[{"entry":reference,"expected_revision":0,"enabled":true}]})).await;
			assert_eq!(status, 200, "{approved}");
			let (status, found) =
				common::get(&app, &token, "/api/registry?kind=topology&query=standard").await;
			assert_eq!(status, 200, "{found}");
			assert_eq!(found[0]["id"], "report-team");
			if !picked {
				start.as_object_mut().unwrap().remove("saved_topology");
			}
		}
		let (status, opened) = if matches!(topology, Start::Configurator) {
			let admin = common::BrowserMapping::new(&runtime, "acme", "alice").await;
			let reference = json!({"id":"settings-model","version":"1.0.0"});
			let entry = json!({"id":reference["id"],"version":reference["version"],"kind":"model",
				"name":{"en":"Settings model"},"description":{"en":"Model for the Configurator"},
				"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":format!("{}/v1",provider.url),
					"context_window":262144,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}});
			let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
			runtime
				.registry
				.register(&tenant, serde_json::from_value(entry).unwrap())
				.await
				.unwrap();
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
		let run = runtime
			.store
			.runs(&TEST_FIXTURE)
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
			_provider: provider,
		}
	}
	async fn card(&self) -> Value {
		let (status, card) = common::get(
			&self.app,
			&self.token,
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
			let run = self
				.runtime
				.store
				.run(&TEST_FIXTURE, self.run)
				.await
				.unwrap();
			if reached(&run) {
				return run;
			}
			assert!(
				!run.phase().is_terminal(),
				"{:?}: {:?}",
				run.phase(),
				run.error
			);
			tick(&worker).await;
		}
		let run = self
			.runtime
			.store
			.run(&TEST_FIXTURE, self.run)
			.await
			.unwrap();
		let last_tool = run.context.events().rev().find_map(|event| match event {
			aidash_domain::context::ContextEvent::Tool { call, result } => {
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
		let mut tx = self
			.runtime
			.store
			.pool
			.fixture_driver()
			.begin()
			.await
			.unwrap();
		sqlx::query("SET LOCAL aidash.scope = 'deployment'")
			.execute(&mut *tx)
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
	async fn followup(&self, text: &str) {
		let (status, msg) = common::post(
			&self.app,
			&self.token,
			&format!("/api/threads/{}/channel-messages", self.thread),
			json!({"content":text,"idempotency_key":Uuid::new_v4()}),
		)
		.await;
		assert_eq!(status, 200, "{msg}");
		aidash_server::apps::workspaces::services::reopening::sweep(&self.runtime)
			.await
			.unwrap();
	}
}

#[rstest::rstest]
#[tokio::test]
async fn words_only_closes_without_team_and_reopening_uses_the_same_run(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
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
	let mut tx = store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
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
	let resumed = scenario
		.runtime
		.store
		.run(&TEST_FIXTURE, scenario.run)
		.await
		.unwrap();
	assert_eq!(resumed.phase(), RunPhase::Thinking);
	assert!(scenario.card().await["conductor"]["goal"]["goal"].is_null());
}

#[rstest::rstest]
#[tokio::test]
async fn no_handoff_before_goal_and_question_goes_to_the_requester(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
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
				json!({"kind":"QUESTION","prompt":"Which report?"}),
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
			.contains("Omit participant")
	);
}

#[rstest::rstest]
#[tokio::test]
async fn applied_team_waits_for_the_person_before_granting_a_tool(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = document(&["thread_read", "human_request"]);
	let mut bad = document(&["not_bound"]);
	bad["participants"][0]["secrets"] = json!(["not_available"]);
	bad["shape"]["why"] = json!("");
	let plan = json!({"tasks":[
		{
			"id":"produce",
			"deliverable":"Report",
			"completion_criteria":"Report cites its sources",
			"topology":document(&[])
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
			call(
				"goal_propose",
				json!({"goal":"Check the report.","saved_topology":null}),
			),
			call("topology_check", json!({"document":bad.to_string()})),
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
			say("No errors found."),
			say("The report is correct."),
			say(r#"{"verdict":"not_yet","reason":"Include the result."}"#),
			say("The participant checked the report and found no errors."),
			say(r#"{"verdict":"met","reason":"The final answer includes the result."}"#),
		],
	)
	.await;
	let waiting = scenario.until(RunPhase::Waiting).await;
	let (id, _) = common::awaited_tool_call(&waiting).expect("Tool grant needs the requester");
	assert!(scenario.card().await["topology"].is_null());
	assert_eq!(
		scenario.card().await["conductor"]["state"],
		"waiting_on_person"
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
			.any(|c| c["thread_id"] == json!(scenario.thread) && c["open_approvals"] == 1)
	);
	let checked = scenario.requests.lock().unwrap()[2]["messages"].to_string();
	assert!(
		checked.contains("tool_unavailable") && checked.contains("secret_unavailable"),
		"{checked}"
	);
	let checked_plan = scenario.requests.lock().unwrap()[3]["messages"].to_string();
	assert!(
		checked_plan.contains("/tasks/1/topology/participants/0/tools")
			&& checked_plan.contains("/tasks/1/topology/participants/0/secrets"),
		"{checked_plan}"
	);
	let (status, approved) =
		common::decide_tool_call(&scenario.app, &scenario.token, id, "allow_once").await;
	assert_eq!(status, 200, "{approved}");
	let waiting = scenario
		.advance_until(|r| r.recovery.handoff_task.is_some())
		.await;
	let attempts = scenario.attempts().await;
	let child = waiting.recovery.handoff_task.unwrap();
	let nested = scenario
		.runtime
		.store
		.task(&TEST_FIXTURE, child)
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
				&& c["shape"] == "one"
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
			let mut tx = scenario
				.runtime
				.store
				.pool
				.fixture_driver()
				.begin()
				.await
				.unwrap();
			sqlx::query("SET LOCAL aidash.scope = 'deployment'")
				.execute(&mut *tx)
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
		if active["participants"][0]["current_work"].is_null() {
			break;
		}
		tick(&worker).await;
	}
	assert!(
		answered,
		"The participant question was not visible on the Card"
	);
	assert!(scenario.card().await["participants"][0]["current_work"].is_null());
	assert_eq!(
		scenario.attempts().await,
		attempts,
		"The Conductor inferred before its participant returned"
	);
	scenario.until(RunPhase::Completed).await;
	let card = scenario.card().await;
	assert_eq!(card["topology"]["revision"], 1);
	assert_eq!(card["participants"][0]["id"], "worker");
	assert_eq!(card["participants"][0]["open_questions"], 0);
	assert_eq!(card["thread_ids"], json!({}));
	// Use the team runtime's stored link map without starting another Node.
	let mut tx = scenario
		.runtime
		.store
		.pool
		.fixture_driver()
		.begin()
		.await
		.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	let (mut stored, nested): (Value, Uuid) = sqlx::query_as(
		"SELECT t.topology, s.thread_id
         FROM threads t JOIN subnodes s ON s.id = (t.topology->>'subnode')::uuid
         WHERE t.id = $1",
	)
	.bind(scenario.thread)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	stored["document"]["participants"]
		.as_array_mut()
		.unwrap()
		.extend([
			json!({"id":"peer","node":"remote","role":"Check","why":"External service"}),
			json!({"id":"reviewer","person":"requester","role":"Approve","why":"Owns the request"}),
		]);
	let thread = |name: &str| json!({"id":name,"participants":["worker","peer"],"writers":["worker"],"ask":[],"pass":[],"why":"Updates"});
	stored["document"]["threads"] = json!([thread("exchange"), thread("missing")]);
	stored["runtime"] = json!({});
	stored["runtime"]["links"] =
		json!({"exchange":nested,"missing":Uuid::new_v4(),"removed":Uuid::new_v4()});

	sqlx::query("UPDATE threads SET topology = $1 WHERE id = $2")
		.bind(stored)
		.bind(scenario.thread)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let projection = scenario.card().await;
	assert_eq!(projection["participants"][2]["id"], "reviewer");
	assert_eq!(projection["participants"][2]["open_questions"], 0);
	assert_eq!(projection["thread_ids"], json!({"exchange":nested}));
	assert_eq!(
		projection["participants"][1],
		json!({"id":"peer","state":"asleep","result":null})
	);
	assert_eq!(
		card["conductor"]["goal"]["verdicts"]
			.as_array()
			.unwrap()
			.len(),
		2
	);
}

#[rstest::rstest]
#[tokio::test]
async fn the_conducted_goal_uses_the_delegated_runs_shell_result(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = document(&[]);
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
			say("Report verified."),
			say("The participant verified the report."),
			say(r#"{"verdict":"met","reason":"The recorded verification succeeded."}"#),
		],
	)
	.await;
	let root = scenario
		.advance_until(|run| run.recovery.handoff_task.is_some())
		.await;
	let child = root.recovery.handoff_task.unwrap();
	let store = &scenario.runtime.store;
	let credential = common::issued_credential(store, "acme", "alice").await;
	let credential_id: Uuid =
		serde_json::from_value(credential["credential"]["id"].clone()).unwrap();
	let mut tx = store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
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
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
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
	let mut tx = store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	sqlx::query("UPDATE threads SET closed_at = now() - interval '32 days' WHERE id = $1")
		.bind(scenario.thread)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	aidash_server::apps::workspaces::services::thread_retention::sweep(store)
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
	aidash_server::apps::workspaces::services::reopening::sweep(&scenario.runtime)
		.await
		.unwrap();
	assert_eq!(scenario.requests.lock().unwrap().len(), before);
}

#[rstest::rstest]
#[tokio::test]
async fn only_a_reader_can_take_the_person_seat_and_receive_a_question(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut team = document(&[]);
	team["participants"].as_array_mut().unwrap().push(json!({"id":"reviewer","person":"requester","role":"Approve the report.","why":"The requester must review it."}));
	team["shape"] = json!({"star":{"hub":"worker","spokes":["reviewer"]},"why":"The worker asks the reviewer."});
	team["threads"] = json!([{"id":"review","participants":["worker","reviewer"],"writers":["worker","reviewer"],"ask":[],"pass":[],"why":"Review the report."}]);
	let mut private = team.clone();
	private["participants"][1]["person"] = json!("bob");
	let mut draft = document(&[]);
	draft["participants"][0]
		.as_object_mut()
		.unwrap()
		.remove("agent");
	draft["participants"][0]["draft"] =
		json!({"policy":"missing","instructions":"Check the report."});
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Review the report."})),
			call("topology_check", json!({"document":private.to_string()})),
			call("topology_check", json!({"document":draft.to_string()})),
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
			.contains("generation_policy_unavailable")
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
				&& c["shape"] == "star")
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

#[rstest::rstest]
#[case::one(false)]
#[case::chain(true)]
#[tokio::test]
async fn a_draft_handoff_reserves_the_policy_and_waits_for_its_approval(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] chain: bool,
) {
	let mut team = document(&[]);
	team["participants"][0]
		.as_object_mut()
		.unwrap()
		.remove("agent");
	team["participants"][0]["draft"] =
		json!({"policy":"review","instructions":"Review totals against the receipts."});
	if chain {
		let mut reviewer = document(&[])["participants"][0].clone();
		reviewer["id"] = json!("reviewer");
		team["participants"].as_array_mut().unwrap().push(reviewer);
		team["shape"] =
			json!({"chain":["worker","reviewer"],"why":"Check totals, then review them."});
		team["threads"] = json!([{"id":"review","participants":["worker","reviewer"],"writers":["worker","reviewer"],"ask":[],"pass":[["worker","reviewer"]],"why":"Pass the checked totals."}]);
		team["exit_points"] = json!(["reviewer"]);
	}
	let mut outside = team.clone();
	outside["participants"][0]["model"] = json!("unlisted@1.0.0");
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Verify the report."})),
			call("topology_check", json!({"document":outside.to_string()})),
			call("topology_apply", json!({"document":team.to_string()})),
			call("work_handoff", json!({"instruction":"Check the totals."})),
		],
	)
	.await;
	let (status, mut template) = common::get(
		&scenario.app,
		&scenario.token,
		"/api/registry/research/1.0.0",
	)
	.await;
	assert_eq!(status, 200, "{template}");
	template["id"] = json!("review-template");
	let (status, policy) = common::post(&scenario.app,&scenario.token,"/api/generation/acme/policies/review",json!({"expected_revision":0,"spec":{
		"enabled":true,"template":template,"permissions":{"roles":[],"groups":[],"attributes":{}},"free_form":{},"approval_required":true,
		"limits":{"max_agents":1,"max_concurrent":1,"max_depth":1,"token_budget":200000,"tokens_per_agent":200000,"lifetime_seconds":3600}
	}})).await;
	assert_eq!(status, 200, "{policy}");
	let waiting = scenario
		.advance_until(|r| {
			if chain {
				r.recovery.team_wait
			} else {
				r.recovery.handoff_task.is_some()
			}
		})
		.await;
	assert!(
		scenario.requests.lock().unwrap().iter().any(|r| {
			r["messages"]
				.to_string()
				.contains("draft_model_unavailable")
		}),
		"captured requests: {}",
		serde_json::to_string(&*scenario.requests.lock().unwrap()).unwrap_or_default()
	);
	let (status, jobs) = common::get(
		&scenario.app,
		&scenario.token,
		"/api/generation/acme/requests",
	)
	.await;
	assert_eq!(status, 200, "{jobs}");
	let jobs = jobs.as_array().unwrap();
	assert_eq!(jobs.len(), 1);
	let job = &jobs[0];
	if chain {
		let card = scenario.card().await;
		let worker = card["participants"]
			.as_array()
			.unwrap()
			.iter()
			.find(|p| p["id"] == "worker")
			.unwrap();
		assert_eq!(worker["current_work"]["id"], job["task_id"]);
	} else {
		assert_eq!(
			job["task_id"],
			json!(waiting.recovery.handoff_task.unwrap())
		);
	}
	assert_eq!(job["status"], "PENDING_APPROVAL");
	assert_eq!(job["policy_id"], "review");
	assert_eq!(
		job["definition"]["config"]["instructions"],
		"Review totals against the receipts."
	);
	assert_eq!(
		scenario
			.runtime
			.store
			.runs(&TEST_FIXTURE)
			.await
			.unwrap()
			.len(),
		if chain { 2 } else { 1 }
	);
	if chain {
		let path = format!(
			"/api/generation/acme/requests/{}/control",
			job["id"].as_str().unwrap()
		);
		let (status, reply) = common::post(
			&scenario.app,
			&scenario.token,
			&path,
			json!({"action":"approve","reason":"Use this draft to check the receipts."}),
		)
		.await;
		assert_eq!(status, 200, "{reply}");
		aidash_server::generation::provision::reconcile(&scenario.runtime)
			.await
			.unwrap();
		let runs = scenario.runtime.store.runs(&TEST_FIXTURE).await.unwrap();
		let generated = runs
			.iter()
			.find(|r| json!(r.task_id) == job["task_id"])
			.expect("approved generated Run");
		assert_eq!(json!(generated.agent_id), job["agent_id"]);
		let inputs = scenario
			.runtime
			.store
			.run_inputs(&TEST_FIXTURE, generated.id)
			.await
			.unwrap();
		assert!(
			inputs
				.iter()
				.any(|i| i.is_data && i.content == "Check the totals.")
		);
	}
}

#[rstest::rstest]
#[case::conductor(false)]
#[case::team_member(true)]
#[tokio::test]
async fn node_handoff_requires_both_sides_and_keeps_the_receivers_card_private(
	#[future(awt)]
	#[from(common::native_peer)]
	home: common::PeerFixture,
	#[future(awt)]
	#[from(common::native_peer)]
	#[with("aidash://receiving-node")]
	receiver: common::PeerFixture,
	#[case] by_member: bool,
) {
	use aidash_domain::tool::conductor;
	let (a, _, _) = home.runtime.parts();
	let (b, _, _) = receiver.runtime.parts();
	let aa = home.application;
	let ba = receiver.application;
	let an = NodeAddress::derived(a.config.deployment.as_str(), "acme");
	let bn = NodeAddress::derived(b.config.deployment.as_str(), "acme");
	let goal = "Review only the twelve receipts.";
	let doc = |node: &NodeAddress| json!({"participants":[{"id":"auditor","node":node,"role":"Audit the receipts.","why":"The supplier keeps the receipts."}],"shape":{"one":"auditor","why":"One supplier owns the records."},"threads":[],"entry_points":["auditor"],"exit_points":["auditor"],"why_entry_exit":"Return the audit."});
	let mut team = doc(&bn);
	if by_member {
		team["participants"]
			.as_array_mut()
			.unwrap()
			.push(document(&[])["participants"][0].clone());
		team["shape"] = json!({"star":{"hub":"worker","spokes":["auditor"]},"why":"The reviewer asks the supplier."});
		team["threads"] = json!([{"id":"audit","participants":["worker","auditor"],"writers":["worker","auditor"],"ask":[["worker","auditor"]],"pass":[],"why":"Ask for the supplier audit."}]);
		team["entry_points"] = json!(["worker"]);
		team["exit_points"] = json!(["worker"]);
	}
	let mut script = vec![
		call("goal_propose", json!({"goal":goal})),
		call("topology_apply", json!({"document":team.to_string()})),
		call(
			"work_handoff",
			json!({"instruction":"Check the twelve receipts."}),
		),
	];
	if by_member {
		script.push(call(
			"ask",
			json!({"thread":"audit","to":"auditor","content":"Audit the twelve receipts."}),
		));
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
	let waiting = scenario.until(RunPhase::Waiting).await;
	let (approval, _) =
		common::awaited_tool_call(&waiting).expect("the requester must approve a Node seat");
	assert!(scenario.card().await["topology"].is_null());
	let (status, decision) =
		common::decide_tool_call(&aa, &scenario.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decision}");
	let source = Harness {
		federation: a.clone(),
	};
	let mut incoming = None;
	for _ in 0..45 {
		let runs = b.store.runs(&TEST_FIXTURE).await.unwrap();
		incoming = runs.into_iter().find(|r| r.agent_id == conductor::ID);
		if incoming.is_some() {
			break;
		}
		// The asking side may be parked while the grant travels; keep polling
		// the receiver instead of failing on an idle worker tick.
		let _ = source.worker_once().await.unwrap();
	}
	let received = incoming.expect("receiver starts its Conductor");
	let child = received.task_id;
	let asker_id = if by_member {
		let runs = a.store.runs(&TEST_FIXTURE).await.unwrap();
		runs.iter()
			.find(|r| r.agent_id == "research")
			.expect("asking team member")
			.id
	} else {
		scenario.run
	};
	assert_eq!(received.agent_id, conductor::ID);
	let history_path = format!(
		"/api/threads/{}/topology/history?limit=100",
		scenario.thread
	);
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
	receiver_responses.lock().unwrap().extend([
		call("topology_check", json!({"document":doc(&an).to_string()})),
		call(
			"human_request",
			json!({"kind":"QUESTION","prompt":"Which currency applies?"}),
		),
	]);
	let worker = Harness {
		federation: b.clone(),
	};
	let mut asked = false;
	for _ in 0..30 {
		let run = b.store.run(&TEST_FIXTURE, run_id).await.unwrap();
		// The run is created waiting for its admission; only a wait after the
		// receiving Conductor has taken a model step is the question wait.
		if run.phase() == RunPhase::Waiting && !receiver_requests.lock().unwrap().is_empty() {
			asked = true;
			break;
		}
		assert!(worker.worker_once().await.unwrap(), "{:?}", run.state);
	}
	assert!(asked);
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
	let inputs = a.store.run_inputs(&TEST_FIXTURE, asker_id).await.unwrap();
	let question = inputs
		.iter()
		.find(|i| {
			i.idempotency_key
				.starts_with(aidash_domain::run_input::NODE_QUESTION_PREFIX)
		})
		.expect("question in the asking Participant's inbox");
	assert!(question.is_data);
	let note: Value = serde_json::from_str(&question.content).unwrap();
	assert_eq!(note["prompt"], "Which currency applies?");
	assert_eq!(note["question"]["task"], json!(child));
	assert_eq!(
		note["reply_tool"],
		if by_member {
			"work_return"
		} else {
			"work_handoff"
		}
	);
	let reply = if by_member {
		call(
			"work_return",
			json!({"content":"Use yen.","question":note["question"]}),
		)
	} else {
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
	if by_member {
		receiver_responses.lock().unwrap().extend([
			say("All twelve receipts use yen."),
			say(r#"{"verdict":"met","reason":"All twelve receipts were checked."}"#),
		]);
		let mut returned = false;
		for _ in 0..35 {
			let inbox = a.store.run_inputs(&TEST_FIXTURE, asker_id).await.unwrap();
			if inbox.iter().any(|i| {
				i.is_data
					&& i.content.contains("All twelve receipts use yen.")
					&& i.idempotency_key.starts_with("team-notice:node-result:")
			}) {
				returned = true;
				break;
			}
			// Completion can make several sequential peer requests in one step.
			// Other coverage tests can keep the runner busy during those requests.
			tokio::time::timeout(std::time::Duration::from_secs(90), tick(&worker))
				.await
				.expect("the receiving worker must finish its federated step");
		}
		assert!(
			returned,
			"the asking member receives the Node's final result"
		);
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
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (runtime, _, _) = fixture.runtime.parts();
	let mut team = document(&["human_request"]);
	team["participants"].as_array_mut().unwrap().push(json!({"id":"reviewer","person":"bob","role":"Review receipts.","why":"Bob can confirm the total."}));
	team["shape"] = json!({"star":{"hub":"worker","spokes":["reviewer"]},"why":"The worker needs the reviewer."});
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
	let approval = scenario.until(RunPhase::Waiting).await;
	let (id, _) = common::awaited_tool_call(&approval).unwrap();
	let (status, decision) =
		common::decide_tool_call(&scenario.app, &scenario.token, id, "allow_once").await;
	assert_eq!(status, 200, "{decision}");
	let bob = common::issued_credential(&scenario.runtime.store, "acme", "bob").await;
	let token = bob["token"].as_str().unwrap();
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let mut pending = None;
	for _ in 0..40 {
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
		assert!(worker.worker_once().await.unwrap());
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
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut doc = document(&[]);
	let mut second = doc["participants"][0].clone();
	second["id"] = json!("reviewer");
	doc["participants"].as_array_mut().unwrap().push(second);
	doc["shape"] = json!({"parallel":[{"one":"worker","why":"independent review"},{"one":"reviewer","why":"independent review"}],"why":"Check in parallel"});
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
	let members = scenario.runtime.store.runs(&TEST_FIXTURE).await.unwrap();
	let mut copies = Vec::new();
	for id in &waiting.recovery.team_tasks {
		let member = members.iter().find(|run| run.task_id == *id).unwrap();
		let inputs = scenario
			.runtime
			.store
			.run_inputs(&TEST_FIXTURE, member.id)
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

#[rstest::rstest]
#[tokio::test]
async fn saved_team_is_approved_then_handed_the_goal_without_a_design_turn(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let doc = document(&[]);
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
	let run = scenario
		.advance_until(|r| r.recovery.handoff_task.is_some())
		.await;
	let card = scenario.card().await;
	assert_eq!(
		card["participants"][0]["current_work"]["id"],
		json!(run.recovery.handoff_task.unwrap())
	);
	assert_eq!(scenario.attempts().await, 1);
	assert!(
		scenario.requests.lock().unwrap()[0]["messages"]
			.to_string()
			.contains("report-team")
	);

	assert_eq!(card["topology"]["document"]["shape"], doc["shape"]);
	let (status, draft) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology/drafts", scenario.thread),
		json!({"revision":1,"name":"Review copy","description":"Inspect reports."}),
	)
	.await;
	assert_eq!(status, 200, "{draft}");
	assert_eq!(draft["kind"], "topology");
	assert_eq!(draft["config"], card["topology"]["document"]);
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
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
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
	assert_eq!(doc["shape"]["one"], doc["participants"][0]["id"]);
	assert!(team["participants"][0]["current_work"].is_null());
	let root = scenario
		.advance_until(|run| run.recovery.handoff_task.is_some())
		.await;
	let task = root.recovery.handoff_task.unwrap();
	let member = scenario
		.runtime
		.store
		.runs(&TEST_FIXTURE)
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
			ContextEvent::Tool { call, result } if call.name == "tenant_overview" => Some(result),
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
#[tokio::test]
async fn conductor_can_choose_an_approved_search_result_when_it_writes_the_goal(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("topology_search", json!({"query":"standard"})),
			call(
				"goal_propose",
				json!({"goal":"Explain the report.","saved_topology":{"id":"report-team","version":"1.0.0"}}),
			),
		],
		Start::Conductor(document(&[])),
	)
	.await;
	let run = scenario
		.advance_until(|r| r.recovery.handoff_task.is_some())
		.await;
	assert_eq!(scenario.attempts().await, 2);
	assert_eq!(
		scenario.card().await["participants"][0]["current_work"]["id"],
		json!(run.recovery.handoff_task.unwrap())
	);
	let requests = scenario.requests.lock().unwrap();
	assert!(requests[1]["messages"].to_string().contains("report-team"));
}

#[rstest::rstest]
#[case::star(true)]
#[case::chain(false)]
#[tokio::test]
async fn three_participants_return_a_single_handoff(
	#[case] star: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let ids = ["lead", "writer", "reviewer"];
	let mut doc = document(&[]);
	let member = doc["participants"][0].clone();
	doc["participants"] = json!(ids.map(|id| {
		let mut p = member.clone();
		p["id"] = json!(id);
		p
	}));
	doc["shape"] = if star {
		json!({"star":{"hub":"lead","spokes":["writer","reviewer"]},"why":"independent checks"})
	} else {
		json!({"chain":ids,"why":"ordered checks"})
	};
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
		let run = scenario
			.runtime
			.store
			.run(&TEST_FIXTURE, scenario.run)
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
		tick(&worker).await;
	}
	scenario.until(RunPhase::Completed).await;
	assert!(scenario.responses.lock().unwrap().is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn a_request_in_a_named_space_keeps_its_team_threads_in_that_space(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut doc = document(&[]);
	let member = doc["participants"][0].clone();
	doc["participants"] = json!(["lead", "writer"].map(|id| {
		let mut p = member.clone();
		p["id"] = json!(id);
		p
	}));
	doc["shape"] = json!({"star":{"hub":"lead","spokes":["writer"]},"why":"one check"});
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
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	let base = format!("/api/threads/{}/topology", scenario.thread);
	let mut edit = json!({"expected_revision":1,"document":document(&[]),"changes":[],"reason":"Use the reviewer.","summary":"Add review."});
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
	let mut tx = scenario
		.runtime
		.store
		.pool
		.fixture_driver()
		.begin()
		.await
		.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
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
	let (status, _)=common::post(&scenario.app,&scenario.token,&path,json!({
        "expected_revision":0,"document":document(&[]),"changes":[{"path":"/shape","before":null,"after":{"one":"worker"}}],
        "reason":"One reviewer is enough.","summary":"Try one reviewer."
    })).await;
	assert_eq!(status, 200);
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
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::open(&fixture, false, vec![]).await;
	let mut doc = document(&["thread_read"]);
	let (status, posted) = common::post(&scenario.app, &scenario.token,
        &format!("/api/threads/{}/topology/requests", scenario.thread),
        json!({"expected_revision":0, "document":doc, "changes":[], "reason":"Read the report.", "summary":"Give the reviewer Thread read access."})).await;
	assert_eq!(status, 200, "{posted}");
	if alter {
		doc["participants"][0]["tools"] = json!(["thread_read", "human_request"]);
	}
	scenario.responses.lock().unwrap().extend([
		call("goal_propose", json!({"goal":"Check the report."})),
		call(
			"topology_apply",
			json!({"document":doc.to_string(),"revision":0,"request":posted["message_id"]}),
		),
		call("work_handoff", json!({"instruction":"Check the report."})),
	]);
	let waiting = scenario
		.advance_until(|r| {
			common::awaited_tool_call(r).is_some() || r.recovery.handoff_task.is_some()
		})
		.await;
	assert_eq!(common::awaited_tool_call(&waiting).is_some(), alter);
	assert_eq!(scenario.card().await["topology"].is_null(), alter);
}

#[rstest::rstest]
#[case::tree("tree")]
#[case::ring("ring")]
#[case::mesh("mesh")]
#[case::board("board")]
#[case::parallel("parallel")]
#[case::parallel_into_one_critic("series")]
#[case::substituted_spoke("substitute")]
#[case::loop_body("loop")]
#[case::overlay("overlay")]
#[tokio::test]
async fn composed_team_returns_to_the_conductor(
	#[case] name: &str,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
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
		let run = scenario
			.runtime
			.store
			.run(&TEST_FIXTURE, scenario.run)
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
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let cases: Vec<Value> = serde_json::from_str(include_str!(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/../crates/aidash-domain/src/topology/tests/runtime_cases.json"
	)))
	.unwrap();
	let doc = &cases.iter().find(|c| c["name"] == "tree").unwrap()["document"];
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
		let mut tx = scenario
			.runtime
			.store
			.pool
			.fixture_driver()
			.begin()
			.await
			.unwrap();
		sqlx::query("SET LOCAL aidash.scope = 'deployment'")
			.execute(&mut *tx)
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
	let mut tx = scenario
		.runtime
		.store
		.pool
		.fixture_driver()
		.begin()
		.await
		.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
		.await
		.unwrap();
	let invalid_posts:i64=sqlx::query_scalar("SELECT count(*) FROM messages WHERE content=$1 AND thread_id IN (SELECT id FROM threads WHERE card_thread_id=$2)")
        .bind("This pair is undeclared.").bind(scenario.thread).fetch_one(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(invalid_posts, 0);
	// The hand-off still held by `a` is the unfinished work the removal must refuse.
	let mut replacement = document(&[]);
	replacement["shape"]["why"] = json!("The requester asked for one reviewer.");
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
				message["role"] == "tool"
					&& message["content"]
						.to_string()
						.contains("The new Topology leaves unfinished work without an Exit Point.")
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

/// #1271 decision 16 and #1272: while work is handed over, a person writing
/// in the Thread wakes the Conductor exactly once. The hand-over stays out, so
/// the Conductor sleeps again until it returns, and the return still carries
/// the Participant's answer. (With nobody writing, the Conductor makes no
/// call at all: `applied_team_waits_for_the_person_before_granting_a_tool`.)
#[rstest::rstest]
#[tokio::test]
async fn a_person_writing_during_a_handoff_wakes_the_conductor_once(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = document(&["thread_read", "human_request"]);
	let scenario = Scenario::open(
		&fixture,
		false,
		vec![
			call(
				"goal_propose",
				json!({"goal":"Check the report.","saved_topology":null}),
			),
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
			say("No errors found."),
			say("The participant checked the report and found no errors."),
			say(r#"{"verdict":"met","reason":"The final answer includes the result."}"#),
		],
	)
	.await;
	let waiting = scenario.until(RunPhase::Waiting).await;
	let (id, _) = common::awaited_tool_call(&waiting).expect("Tool grant needs the requester");
	let (status, approved) =
		common::decide_tool_call(&scenario.app, &scenario.token, id, "allow_once").await;
	assert_eq!(status, 200, "{approved}");
	let handed = scenario
		.advance_until(|r| r.recovery.handoff_task.is_some())
		.await;
	let child = handed.recovery.handoff_task.unwrap();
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
	assert_eq!(
		scenario.attempts().await,
		before + 1,
		"The person's message woke the Conductor other than once"
	);
	let run = scenario
		.runtime
		.store
		.run(&TEST_FIXTURE, scenario.run)
		.await
		.unwrap();
	assert_eq!(run.phase(), RunPhase::Waiting);
	assert_eq!(
		run.recovery.handoff_task,
		Some(child),
		"The Conductor stopped waiting for the hand-over it still has out"
	);

	let mut tx = scenario
		.runtime
		.store
		.pool
		.fixture_driver()
		.begin()
		.await
		.unwrap();
	sqlx::query("SET LOCAL aidash.scope = 'deployment'")
		.execute(&mut *tx)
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
		messages.contains("work_return") && messages.contains("No errors found.")
	});
	assert!(
		returned,
		"The hand-over's answer did not reach the Conductor"
	);
}
