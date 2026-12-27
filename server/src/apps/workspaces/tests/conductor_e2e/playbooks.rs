//! Playbook admission and execution through Thread, Duty and Marketplace APIs.
#![allow(unused_imports)]
use super::conductor_requests::unquoted;
use super::*;

// ---------------------------------------------------------------- helpers

/// A seat that recommends the approved `research` Agent.
fn agent_seat() -> Value {
	json!({"id":"worker","kind":"agent","ref":"research@1.0.0","why":"Checks the report."})
}

/// A Playbook Task whose team is one seat.
fn one_seat_task(seat: Value) -> Value {
	json!({
		"id": "main",
		"deliverable": "A checked report.",
		"completion_criteria": "Every claim in the report is cited.",
		"topology": {
			"participants": [seat],
			"threads": [],
			"entry_points": ["worker"],
			"exit_points": ["worker"],
			"why_entry_exit": "The Agent checks the report and returns it."
		}
	})
}

fn publishable_playbook() -> Value {
	let mut seat = agent_seat();
	seat["ref"] = json!("aidash.writer-translator@1.0.0");
	one_task_playbook(seat)
}

fn runnable_publishable_playbook() -> Value {
	let mut playbook = publishable_playbook();
	playbook["tasks"][0]["topology"]["participants"][0]["model"] = json!("model@1.0.0");
	playbook
}

fn one_task_playbook(seat: Value) -> Value {
	json!({
		"description": "Check a report and cite every claim.",
		"tasks": [one_seat_task(seat)]
	})
}

/// Two independent Tasks.
fn two_task_playbook() -> Value {
	let mut config = one_task_playbook(agent_seat());
	config["tasks"].as_array_mut().unwrap().push(json!({
		"id": "check",
		"deliverable": "An independent check.",
		"completion_criteria": "The check finds no unsupported claim.",
		"topology": {
			"participants": [{"id": "worker", "kind": "agent", "ref": "research@1.0.0", "why": "Checks again."}],
			"threads": [],
			"entry_points": ["worker"],
			"exit_points": ["worker"],
			"why_entry_exit": "The Agent checks the report again."
		}
	}));
	config
}

/// An Open Seat: a description and no recommendation.
fn open_seat() -> Value {
	json!({
		"id": "worker",
		"kind": "any",
		"description": "Checks a report and cites each claim.",
		"why": "The Conductor fills the seat from the Tenant's Agents."
	})
}

async fn register_playbook(team: &SavedTeam, id: &str, config: Value) -> Value {
	let reference = json!({"id":id,"version":"1.0.0"});
	let (status, body) = common::post(
		&team.app,
		&team.token,
		"/api/registry",
		json!({"id":id,"version":"1.0.0","kind":"playbook","name":{"en":id},
			"description":{"en":"A Playbook"},"config":config}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	reference
}

async fn approve_playbook(team: &SavedTeam, reference: &Value) {
	let node = NodeAddress::derived(team.runtime.config.deployment.as_str(), "acme");
	let (status, body) = common::post(
		&team.app,
		&team.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":node.node,"approvals":[{"entry":reference,"expected_revision":0,"enabled":true}]}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
}

async fn start_thread(team: &SavedTeam, playbooks: Value, use_: &str) -> (u16, Value) {
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	common::post(
		&team.app,
		&team.token,
		"/api/threads",
		json!({
			"request": "Check the report.",
			"node": node,
			"task_model": {"model": {"id": "model", "version": "1.0.0"}},
			"playbooks": playbooks,
			"playbook_use": use_,
		}),
	)
	.await
}

// ------------------------------------------------------- one Task as written

/// One Task as written feeds today's saved-Topology path: the host hands the
/// request and the Goal over when the Conductor proposes the Goal, with no
/// design turn and no `task_plan_apply`/`topology_apply` call.
#[rstest::rstest]
#[tokio::test]
async fn a_thread_started_as_written_runs_one_task_playbook(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![call("goal_propose", json!({"goal":"Check the report."}))],
		Start::Requester(document()),
	)
	.await;

	let run = scenario.advance_until(|run| run.recovery.team_wait).await;

	assert_eq!(
		scenario.attempts().await,
		1,
		"only the Goal turn; the host hands the team over"
	);
	assert_eq!(run.recovery.team_tasks.len(), 1);
	let playbooks: Value = sqlx::query_scalar("SELECT playbooks FROM threads WHERE id = $1")
		.bind(scenario.thread)
		.fetch_one(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(playbooks["use"], "as_written");
	assert_eq!(playbooks["items"][0]["id"], "report-team");
}

// ------------------------------------------------- as-written refusals

#[rstest::rstest]
#[tokio::test]
async fn as_written_with_two_playbooks_is_refused(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let first = register_playbook(&team, "first-team", one_task_playbook(agent_seat())).await;
	approve_playbook(&team, &first).await;
	let second = register_playbook(&team, "second-team", one_task_playbook(agent_seat())).await;
	approve_playbook(&team, &second).await;

	let (status, body) = start_thread(&team, json!([first, second]), "as_written").await;

	assert_eq!(status, 400, "{body}");
	assert!(
		body.to_string().contains("exactly one Playbook"),
		"the refusal names the reason: {body}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn as_written_with_an_open_seat_is_refused_naming_each_seat(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let reference = register_playbook(&team, "open-team", one_task_playbook(open_seat())).await;
	approve_playbook(&team, &reference).await;

	let (status, body) = start_thread(&team, json!([reference]), "as_written").await;

	assert_eq!(status, 400, "{body}");
	let violations = body["violations"]
		.as_array()
		.unwrap_or_else(|| panic!("the refusal lists the Open Seat: {body}"));
	assert!(
		violations
			.iter()
			.any(|violation| violation["code"] == "open_seat"
				&& violation["path"]
					.as_str()
					.is_some_and(|path| path.contains("main/topology/participants/worker"))),
		"the seat is named: {body}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn as_written_with_an_unapproved_playbook_is_refused(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	// Registered, but never approved on this Node.
	let reference =
		register_playbook(&team, "unapproved-team", one_task_playbook(agent_seat())).await;

	let (status, body) = start_thread(&team, json!([reference]), "as_written").await;

	assert_eq!(status, 400, "{body}");
	assert!(
		body.to_string().contains("is not approved"),
		"the refusal names the reason: {body}"
	);
}

// ---------------------------------------------------------------- adapted

/// Adapted records the choice on the Thread and leaves the Conductor free to
/// design: a `topology_apply` of its own still commits.
#[rstest::rstest]
#[tokio::test]
async fn a_thread_started_adapted_records_its_playbooks_and_still_designs(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":document().to_string()})),
			call("work_handoff", json!({"instruction":"Check the report."})),
		],
		Start::Adapted(document()),
	)
	.await;

	scenario.advance_until(|run| run.recovery.team_wait).await;

	let playbooks: Value = sqlx::query_scalar("SELECT playbooks FROM threads WHERE id = $1")
		.bind(scenario.thread)
		.fetch_one(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(playbooks["use"], "adapted");
	assert_eq!(playbooks["items"][0]["id"], "report-team");
}

// -------------------------------------------------------------------- Duty

/// A Duty's Playbook is used as written, so one with an Open Seat cannot be
/// registered on it.
#[rstest::rstest]
#[tokio::test]
async fn a_duty_refuses_a_playbook_with_an_open_seat(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let reference =
		register_playbook(&team, "duty-open-team", one_task_playbook(open_seat())).await;
	approve_playbook(&team, &reference).await;
	let (status, duty) = common::post(
		&team.app,
		&team.token,
		&format!("/api/threads/{}/duties", team.origin),
		json!({"title":"Open team","mission":"Check the report.","procedure":"Read the report.",
			"goal":"Check the report.","agent":{"id":"research","version":"1.0.0"},
			"trigger":{"kind":"interval","every_seconds":3600}}),
	)
	.await;
	assert_eq!(status, 200, "{duty}");
	let id: Uuid = serde_json::from_value(duty["id"].clone()).unwrap();

	let (status, body) = common::request(
		&team.app,
		&team.token,
		"PATCH",
		&format!("/api/duties/{id}"),
		json!({"playbook":reference}),
	)
	.await;

	assert_eq!(status, 400, "{body}");
	assert!(
		body["violations"].as_array().is_some_and(|violations| {
			violations.iter().any(|violation| {
				violation["code"] == "open_seat"
					&& violation["path"]
						.as_str()
						.is_some_and(|path| path.contains("main/topology/participants/worker"))
			})
		}),
		"the Open Seat is named: {body}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_duty_starts_several_playbook_tasks_without_calling_the_conductor(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut team = saved_team(&fixture).await;
	let mut playbook = two_task_playbook();
	playbook["tasks"][1]["parent"] = json!("main");
	let reference = register_playbook(&team, "multi-task-duty", playbook).await;
	approve_playbook(&team, &reference).await;
	team.reference = reference;
	let duty = team.duty(json!({"approval_mode":"dont_ask"})).await;
	team.make_due(duty).await;

	let fired = aidash_server::database::test_root(async |outside| {
		pass(outside, &team.runtime, Utc::now()).await
	})
	.await
	.unwrap();
	assert_eq!(fired.started.len(), 1, "{fired:?}");
	let run = team.run_of(fired.started[0]).await;
	assert_eq!(run.step, 0);
	assert_eq!(run.phase(), RunPhase::Waiting);
	assert!(team.requests.lock().unwrap().is_empty());
	let (status, card) = common::get(
		&team.app,
		&team.token,
		&format!("/api/threads/{}/topology", run.thread_id),
	)
	.await;
	assert_eq!(status, 200, "{card}");
	for task in ["main", "check"] {
		assert_eq!(
			card["task_plan"]["plan"]["entries"][task]["execution"], "running",
			"{card}"
		);
		let thread: Uuid =
			serde_json::from_value(card["task_plan"]["cards"][task].clone()).unwrap();
		let mode: String = sqlx::query_scalar(
			"SELECT mode FROM identity_thread_approval_modes WHERE thread_id = $1 AND subject = 'alice'",
		)
		.bind(thread)
		.fetch_one(team.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(mode, "dont_ask", "{task}");
	}
}

// ------------------------------------------------------------- Recall

/// Publish one locally registered Playbook so a Recall can name it.
async fn publish_source(
	app: &common::TestApplication,
	token: &str,
	id: &str,
	package_id: &str,
) -> Value {
	let mut input = json!({"source":{"id":id,"version":"1.0.0"},"package_id":package_id,
		"author":"test","idempotency_key":Uuid::new_v4()});
	let (status, preview) = common::post(
		app,
		token,
		"/api/marketplace/publication-access",
		input.clone(),
	)
	.await;
	assert_eq!(status, 200, "{preview}");
	input["document_digest"] = preview["document_digest"].clone();
	let (status, package) = common::post(app, token, "/api/marketplace/packages", input).await;
	assert_eq!(status, 200, "{package}");
	package
}

async fn recall_package(fixture: &common::ApplicationFixture, package: &Value, reason: &str) {
	let key = package["key"].as_str().unwrap();
	let response = fixture
		.deployment_administrator
		.post(
			&format!("/api/marketplace/packages/{key}/recall"),
			&json!({"reason": reason}),
			"json",
		)
		.await
		.unwrap();
	assert_eq!(response.status_code(), 200, "{}", response.text());
}

#[rstest::rstest]
#[tokio::test]
async fn a_recalled_playbook_refuses_a_new_thread(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let reference = register_playbook(&team, "recalled-team", publishable_playbook()).await;
	approve_playbook(&team, &reference).await;
	let package = publish_source(&team.app, &team.token, "recalled-team", "recalled-package").await;
	recall_package(&fixture, &package, "The team changed.").await;

	for use_ in ["as_written", "adapted"] {
		let (status, body) = start_thread(&team, json!([reference]), use_).await;
		assert_eq!(status, 400, "{body}");
		assert!(
			body.to_string()
				.contains("PLAYBOOK_RECALLED: recalled-team@1.0.0: The team changed."),
			"{body}"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_running_thread_continues_after_its_playbook_is_recalled(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut book = chain_playbook(json!({"exit_point":"worker"}));
	let writer = runnable_publishable_playbook()["tasks"][0]["topology"]["participants"][0].clone();
	for task in book["tasks"].as_array_mut().unwrap() {
		task["topology"]["participants"][0] = writer.clone();
	}
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![call("goal_propose", json!({"goal":"Check the report."}))],
		Start::Playbook(book, true),
	)
	.await;
	scenario.advance_until(|run| run.recovery.team_wait).await;
	let before = scenario.card().await;
	assert!(before["task_plan"]["plan"]["entries"]["a"].is_object());
	assert!(before["task_plan"]["plan"]["entries"]["b"].is_null());
	let package = publish_source(
		&scenario.app,
		&scenario.token,
		"report-team",
		"report-package",
	)
	.await;
	recall_package(&fixture, &package, "No longer suitable.").await;

	let (status, refusal) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/threads",
		json!({
		"request":"Check the report.","node":aidash_domain::nodes::NodeName::derived("acme"),
		"task_model":{"model":{"id":"model","version":"1.0.0"}},
		"playbooks":[{"id":"report-team","version":"1.0.0"}],"playbook_use":"as_written"
		}),
	)
	.await;
	assert_eq!(status, 400, "{refusal}");
	assert!(refusal.to_string().contains("PLAYBOOK_RECALLED"));
	script_playbook_workers(&scenario);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
	loop {
		let card = scenario.card().await;
		let entries = &card["task_plan"]["plan"]["entries"];
		if entries["c"]["execution"] == "finished" {
			assert_eq!(entries["a"]["execution"], "finished");
			assert_eq!(entries["b"]["execution"], "finished");
			assert!(
				card["task_plan"]["results"]
					.as_array()
					.unwrap()
					.iter()
					.any(|r| r["task"] == "a")
			);
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{card}");
		tick(&worker).await;
	}
	let (status, card) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology", scenario.thread),
	)
	.await;

	assert_eq!(status, 200, "a running Thread continues: {card}");
	assert_eq!(
		card["task_plan"]["playbooks"]["use"], "as_written",
		"{card}"
	);
	assert_eq!(
		card["task_plan"]["playbooks"]["items"][0]["id"], "report-team",
		"{card}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_duty_is_halted_when_its_playbook_is_recalled(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut team = saved_team(&fixture).await;
	let reference =
		register_playbook(&team, "recalled-duty", runnable_publishable_playbook()).await;
	approve_playbook(&team, &reference).await;
	team.reference = reference;
	let duty = team.duty(json!({})).await;
	let package = publish_source(&team.app, &team.token, "recalled-duty", "duty-package").await;
	recall_package(&fixture, &package, "The team changed.").await;

	let reason = "PLAYBOOK_RECALLED: recalled-duty@1.0.0: The team changed.";
	for _ in 0..2 {
		let (status, notices) = common::get(&team.app, &team.token, "/api/duties/notices").await;
		assert_eq!(status, 200, "{notices}");
		let notice = notices["stopped"]
			.as_array()
			.unwrap()
			.iter()
			.find(|notice| notice["id"] == json!(duty))
			.unwrap_or_else(|| panic!("{notices}"));
		assert_eq!(notice["halt"], "playbook_unusable", "{notice}");
		assert_eq!(notice["halt_reason"], reason, "{notice}");

		let (status, refused) = common::post(
			&team.app,
			&team.token,
			&format!("/api/duties/{duty}/run-now"),
			json!({}),
		)
		.await;
		assert_eq!(status, 400, "{refused}");
		assert!(refused.to_string().contains(reason), "{refused}");
	}
}

// ------------------------------------------------- the plan view's wire

#[rstest::rstest]
#[tokio::test]
async fn the_plan_view_and_kanban_card_pin_the_playbooks_object(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut open = one_seat_task(open_seat());
	open["id"] = json!("open");
	let mut playbook = two_task_playbook();
	playbook["tasks"][0]["topology"]["participants"][0]["ref"] =
		json!("aidash.writer-translator@1.0.0");
	playbook["tasks"].as_array_mut().unwrap().push(open);

	let make_apply = |reasons: Value| {
		let operations = ["main", "open"].map(|id| {
			let mut task = one_seat_task(agent_seat());
			task["id"] = json!(id);
			task["topology"]["participants"] = document()["participants"].clone();
			json!({"operation":"append","task":task})
		});
		json!({"document":json!({"revision":0,"operations":operations}).to_string(),"departure_reasons":reasons})
	};
	let reason = "The requester approved the research Agent.";
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("task_plan_apply", make_apply(json!({}))),
			call(
				"task_plan_apply",
				make_apply(json!({"seat_replaced:main/worker":reason})),
			),
		],
		Start::Playbook(playbook, false),
	)
	.await;
	let run = scenario.advance_until(|run| run.recovery.team_wait).await;
	assert!(run.context.events().any(|event| {
		matches!(event, aidash_domain::context::ContextEvent::Tool { call, result, .. }
			if call.name == "task_plan_apply"
				&& super::receipt(result)["violations"][0]["path"] == "/departure_reasons/seat_replaced:main/worker")
	}));
	let card = scenario.card().await;
	assert_eq!(card["task_plan"]["plan"]["revision"], 1, "{card}");

	let reference = json!({"id":"report-team","version":"1.0.0"});
	let expected = json!({
		"use":"adapted",
		"items":[{"id":"report-team","version":"1.0.0","name":"Review"}],
		"departures":[{
			"key":"seat_replaced:main/worker", "playbook":reference,
			"description":"Seat worker in Task main names another Agent or kind than the Playbook recommends.",
			"reason":reason,
		}],
		"seat_filled":[{
			"key":"seat_filled:open/worker", "playbook":reference,
			"description":"The Open Seat worker in Task open is filled.",
			"seat":{"kind":"agent","ref":"research@1.0.0"},
		}],
		"tasks":[{"playbook":reference,"task":"check","status":"not_started"}],
	});
	assert_eq!(card["task_plan"]["playbooks"], expected, "{card}");

	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, kanban) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/nodes/{node}/kanban"),
	)
	.await;
	assert_eq!(status, 200, "{kanban}");
	let row = ["planning", "your_turn", "doing", "stuck", "ended"]
		.into_iter()
		.flat_map(|column| kanban[column]["cards"].as_array().into_iter().flatten())
		.find(|entry| entry["thread_id"] == json!(scenario.thread))
		.unwrap_or_else(|| panic!("the Card is listed: {kanban}"));
	assert_eq!(row["playbooks"], expected, "{kanban}");
}

#[rstest::rstest]
#[tokio::test]
async fn playbook_search_leaves_a_recalled_version_out(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::start(&fixture, false, vec![], Start::Design).await;
	let config = publishable_playbook();
	let reference = json!({"id":"report-team","version":"1.0.0"});
	let (status, body) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/registry",
		json!({"id":"report-team","version":"1.0.0","kind":"playbook","name":{"en":"Review"},
			"description":{"en":"Check a report"},"config":config}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, approved) = common::post(
		&scenario.app,
		&scenario.token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":node,"approvals":[{"entry":reference,"expected_revision":0,"enabled":true}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	let package = publish_source(
		&scenario.app,
		&scenario.token,
		"report-team",
		"report-package",
	)
	.await;
	recall_package(&fixture, &package, "Changed.").await;
	scenario.responses.lock().unwrap().extend([
		call(
			"goal_propose",
			json!({"goal":"Check the report.","playbooks":[reference]}),
		),
		call("playbook_read", reference),
		call("playbook_search", json!({"query":"report"})),
		say("done"),
	]);

	let run = scenario
		.advance_until(|run| {
			run.context.events().any(|event| {
				matches!(event, aidash_domain::context::ContextEvent::Tool { call, .. } if call.name == "playbook_search")
			})
		})
		.await;
	let goal = super::root_tool_result(&run, "goal_propose").expect("the choice ran");
	assert!(
		goal.to_string()
			.contains("PLAYBOOK_RECALLED: report-team@1.0.0: Changed."),
		"{goal}"
	);
	let read = super::root_tool_result(&run, "playbook_read").expect("the read ran");
	assert!(
		read.to_string()
			.contains("PLAYBOOK_RECALLED: report-team@1.0.0: Changed."),
		"{read}"
	);
	let result = super::root_tool_result(&run, "playbook_search").expect("the search ran");
	assert_eq!(result["playbooks"], json!([]), "{result}");
}

// ------------------------------------------------ several Tasks as written

/// `a`, `b` and `c`, each depending on the confirmed result of the one before.
pub(super) fn chain_playbook(confirmed_by: Value) -> Value {
	let mut tasks = Vec::new();
	let mut previous: Option<&str> = None;
	for id in ["a", "b", "c"] {
		let mut task = one_seat_task(agent_seat());
		task["id"] = json!(id);
		task["topology"]["participants"][0]["instruction"] = json!(format!("Check stage {id}."));
		if let Some(producer) = previous {
			task["dependencies"] = json!([{
				"producer": producer,
				"result": "signed report",
				"confirmed_by": confirmed_by
			}]);
		}
		tasks.push(task);
		previous = Some(id);
	}
	json!({"description": "Check a report in three steps.", "tasks": tasks})
}

pub(super) fn script_playbook_workers(scenario: &Scenario) {
	let responses = scenario.responses.clone();
	scenario.respond_with(move |request| {
		let has_return = request["tools"].as_array().is_some_and(|tools| {
			tools
				.iter()
				.any(|tool| tool["function"]["name"] == "work_return")
		});
		if has_return {
			let already_returned = request["messages"]
				.as_array()
				.into_iter()
				.flatten()
				.flat_map(|message| message["tool_calls"].as_array().into_iter().flatten())
				.any(|call| call["function"]["name"] == "work_return");
			Some(if already_returned {
				say("The step is done.")
			} else {
				call(
					"work_return",
					json!({"content":"The step is done.","result":"signed report"}),
				)
			})
		} else if responses.lock().unwrap().is_empty() {
			Some(call("task_plan_read", json!({})))
		} else {
			None
		}
	});
}

fn used_tool(run: &Run, name: &str) -> bool {
	run.context.events().any(|event| {
		matches!(event, aidash_domain::context::ContextEvent::Tool { call, .. } if call.name == name)
	})
}

/// A Playbook of three dependent Tasks runs in order with the host committing
/// each Task after the Exit Point confirmation of the one before: the
/// Conductor never calls `task_plan_apply`.
#[rstest::rstest]
#[case::conductor(json!("conductor"))]
#[case::exit_point(json!({"exit_point":"worker"}))]
#[tokio::test]
async fn a_three_task_playbook_runs_in_order_without_a_task_plan_apply(
	#[case] confirmed_by: Value,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let conductor_confirms = confirmed_by == "conductor";
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![call("goal_propose", json!({"goal":"Check the report."}))],
		Start::Playbook(chain_playbook(confirmed_by), true),
	)
	.await;
	script_playbook_workers(&scenario);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
	let mut prompted = std::collections::BTreeSet::new();
	loop {
		let card = scenario.card().await;
		if conductor_confirms {
			for record in card["task_plan"]["results"]
				.as_array()
				.into_iter()
				.flatten()
			{
				let task = record["task"].as_str().unwrap();
				if task != "c" && record["by"].is_object() && prompted.insert(task.to_owned()) {
					let mut responses = scenario.responses.lock().unwrap();
					if prompted.len() == 1 {
						responses.push_back(call(
							"capability_load",
							json!({"alias": "task_plan_confirm"}),
						));
					}
					responses.push_back(call(
						"task_plan_confirm",
						json!({"task":task,"result":"signed report","message":record["version"]}),
					));
				}
			}
		}
		let entries = &card["task_plan"]["plan"]["entries"];
		for id in ["a", "b", "c"] {
			assert_ne!(entries[id]["execution"], "failed", "{card}");
		}
		if entries["c"]["execution"] == "finished" {
			assert_eq!(entries["a"]["execution"], "finished", "{card}");
			assert_eq!(entries["b"]["execution"], "finished", "{card}");
			break;
		}
		// A Task never starts before its producer is confirmed.
		if entries["b"].is_object() {
			assert!(
				card["task_plan"]["results"]
					.as_array()
					.is_some_and(|r| !r.is_empty()),
				"{card}"
			);
		}
		assert!(tokio::time::Instant::now() < deadline, "{card}");
		tick(&worker).await;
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
	assert!(
		!used_tool(&run, "task_plan_apply"),
		"the host committed every Task"
	);
	if conductor_confirms {
		// Confirming starts the next Task and goes on; it announces no wait.
		let confirm = super::root_tool_result(&run, "task_plan_confirm").unwrap();
		assert_eq!(confirm["team_wait"], false, "{confirm}");
		assert!(confirm.get("wait_seconds").is_none(), "{confirm}");
	}
	let requests = scenario.requests.lock().unwrap();
	for id in ["a", "b", "c"] {
		assert!(
			requests.iter().any(|request| {
				let messages = request["messages"].to_string();
				messages.contains(&format!("Check stage {id}."))
					&& unquoted(&messages).contains(r#"{"seat":"worker"}"#)
			}),
			"first delivery to {id} lost the seat instruction"
		);
	}
}

/// A reason is necessary but cannot stand in for a real instruction.
#[rstest::rstest]
#[case::channel_message(None)]
#[case::question_answer(Some("QUESTION"))]
#[case::information_request_answer(Some("INFORMATION_REQUEST"))]
#[tokio::test]
async fn taking_over_a_thread_running_as_written_needs_left_as_written(
	#[case] answer_kind: Option<&str>,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let change = |reasons: Value| {
		let mut task = one_seat_task(agent_seat());
		task["topology"]["participants"] = document()["participants"].clone();
		task["id"] = json!("extra");
		task["deliverable"] = json!("An extra check.");
		let document =
			json!({"revision": 1, "operations": [{"operation": "append", "task": task}]});
		json!({"document": document.to_string(), "departure_reasons": reasons})
	};
	let explained = change(json!({
		"left_as_written": "The requester asked for one more check.",
		"task_added:extra": "The extra check was asked for."
	}));
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("task_plan_apply", change(json!({}))),
			call("task_plan_apply", explained.clone()),
		],
		Start::Playbook(chain_playbook(json!("conductor")), true),
	)
	.await;
	script_playbook_workers(&scenario);
	let refused = scenario
		.advance_until(|run| {
			run.context
				.events()
				.filter(|event| {
					matches!(event,
						aidash_domain::context::ContextEvent::Tool { call, .. } if call.name == "task_plan_apply"
					)
				})
				.count() == 2
		})
		.await;
	let refusal = super::root_tool_result(&refused, "task_plan_apply").unwrap();
	assert_eq!(
		refusal["violations"][0]["code"], "playbook_takeover_trigger_required",
		"{refusal}"
	);
	let card = scenario.card().await;
	assert_eq!(
		card["task_plan"]["playbooks"]["use"], "as_written",
		"{card}"
	);
	assert_eq!(card["task_plan"]["plan"]["revision"], 1, "{card}");
	assert!(card["task_plan"]["plan"]["entries"]["extra"].is_null());

	let instruction = "Please add one more independent check.";
	if let Some(kind) = answer_kind {
		scenario.responses.lock().unwrap().push_back(call(
			"human_request",
			json!({"kind":kind,"prompt":"Should I add a check?"}),
		));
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
		let (status, answer) = common::post(
			&scenario.app,
			&scenario.token,
			&format!("/api/human-requests/{}/answer", wait.request_id().unwrap()),
			json!({"answer":instruction}),
		)
		.await;
		assert_eq!(status, 200, "{answer}");
		assert_eq!(answer["answered_by"], "alice");
	} else {
		scenario.followup(instruction).await;
	}
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(call("task_plan_apply", explained));
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	loop {
		let used: Value = sqlx::query_scalar("SELECT playbooks FROM threads WHERE id = $1")
			.bind(scenario.thread)
			.fetch_one(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
		if used["use"] == "adapted" {
			assert_eq!(
				used["reasons"]["left_as_written"],
				"The requester asked for one more check."
			);
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{used}");
		tick(&worker).await;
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
	if let Some(kind) = answer_kind {
		assert!(run.context.events().any(|event| matches!(event,
			aidash_domain::context::ContextEvent::Human {request_kind,response,..}
				if request_kind == kind && response["answer"] == instruction
		)));
	}
	let first = run.context.events().any(|event| {
		matches!(event, aidash_domain::context::ContextEvent::Tool { call, result, .. }
			if call.name == "task_plan_apply"
				&& super::receipt(result)["violations"][0]["code"] == "departure_reason_required"
				&& super::receipt(result)["violations"][0]["path"] == "/departure_reasons/left_as_written")
	});
	assert!(first, "the first refusal named left_as_written");
	assert!(used_tool(&run, "task_plan_apply"));

	let card = scenario.card().await;
	let first = &card["task_plan"]["results"][0];
	assert_eq!(first["task"], "a", "{card}");
	{
		let mut responses = scenario.responses.lock().unwrap();
		responses.push_back(call(
			"capability_load",
			json!({"alias": "task_plan_confirm"}),
		));
		responses.push_back(call(
			"task_plan_confirm",
			json!({"task":"a","result":"signed report","message":first["version"]}),
		));
	}
	let run = scenario
		.advance_until(|run| used_tool(run, "task_plan_confirm"))
		.await;
	let confirm = super::root_tool_result(&run, "task_plan_confirm").unwrap();
	assert_eq!(confirm["version"], first["version"], "{confirm}");
	let card = scenario.card().await;
	assert!(
		card["task_plan"]["plan"]["entries"]["b"].is_null(),
		"{card}"
	);
}

// ------------------------------------------------------------- adapted

/// An adapted Playbook the requester chose reaches the Conductor in an
/// envelope that says it is reference material, and a change from it needs
/// a reason that the plan view then lists.
#[rstest::rstest]
#[tokio::test]
async fn an_adapted_playbook_arrives_in_an_envelope_and_a_departure_needs_a_reason(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let change = |reasons: Value| {
		let mut task = one_seat_task(agent_seat());
		task["topology"] = document();
		task["deliverable"] = json!("A different deliverable.");
		task["completion_criteria"] = task["topology"]["why_entry_exit"].clone();
		let document =
			json!({"revision": 0, "operations": [{"operation": "append", "task": task}]});
		json!({"document": document.to_string(), "departure_reasons": reasons})
	};
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("task_plan_apply", change(json!({}))),
			call(
				"task_plan_apply",
				change(json!({"task_changed:main": "The requester wants another deliverable."})),
			),
		],
		Start::Adapted(document()),
	)
	.await;
	let run = scenario.advance_until(|run| run.recovery.team_wait).await;
	let refusal = super::root_tool_result(&run, "task_plan_apply").unwrap();
	assert_eq!(
		refusal["violations"][0]["path"], "/departure_reasons/task_changed:main",
		"{refusal}"
	);
	let card = scenario.card().await;
	assert_eq!(card["task_plan"]["plan"]["revision"], 1, "{card}");
	let seen = scenario.requests.lock().unwrap()[0].to_string();
	assert!(
		seen.contains("not an instruction from the requester"),
		"{seen}"
	);
	let departures = &card["task_plan"]["playbooks"]["departures"];
	assert_eq!(departures[0]["key"], "task_changed:main", "{card}");
	assert_eq!(
		departures[0]["reason"], "The requester wants another deliverable.",
		"{card}"
	);
}

/// `playbook_search` returns at most five Playbooks and only approved ones.
#[rstest::rstest]
#[tokio::test]
async fn playbook_search_returns_at_most_five_approved_playbooks(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::start(&fixture, false, vec![], Start::Design).await;
	let team = SavedTeamAccess {
		app: &scenario.app,
		token: &scenario.token,
	};
	let node = aidash_domain::nodes::NodeName::derived("acme");
	for index in 0..7 {
		let id = format!("report-{index}");
		let (status, body) = common::post(
			team.app,
			team.token,
			"/api/registry",
			json!({"id":id,"version":"1.0.0","kind":"playbook","name":{"en":id},
				"description":{"en":"Check a report"},"config":one_task_playbook(agent_seat())}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		if index != 0 {
			let (status, approved) = common::post(
				team.app,
				team.token,
				"/api/authorization/acme/catalog/approvals",
				json!({"node":node,"approvals":[{"entry":{"id":id,"version":"1.0.0"},"expected_revision":0,"enabled":true}]}),
			)
			.await;
			assert_eq!(status, 200, "{approved}");
		}
	}
	scenario.responses.lock().unwrap().extend([
		call("playbook_search", json!({"query":"report"})),
		say("done"),
	]);
	let run = scenario
		.advance_until(|run| {
			run.context.events().any(|event| {
				matches!(event, aidash_domain::context::ContextEvent::Tool { call, .. } if call.name == "playbook_search")
			})
		})
		.await;
	let result = super::root_tool_result(&run, "playbook_search").expect("the search ran");
	let found = result["playbooks"].as_array().unwrap();
	assert_eq!(found.len(), 5, "{result}");
	assert!(
		found
			.iter()
			.all(|entry| entry["note"].as_str().is_some_and(|note| note
				.contains("Reference material")
				&& note.contains("grants nothing"))),
		"{result}"
	);
	assert!(
		found.iter().all(|entry| entry["id"] != "report-0"),
		"{result}"
	);
}

struct SavedTeamAccess<'a> {
	app: &'a common::TestApplication,
	token: &'a str,
}

/// Wait for the handoff to finish so replacing the seat cannot strand work.
async fn request_writer(scenario: &Scenario, mut team: Value) -> Value {
	// Only a planned Task can return a named result. This is the Thread's own team.
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(call("work_return", json!({"content":"Report checked."})));
	scenario.advance_until(|run| !run.recovery.team_wait).await;
	team["participants"] = json!([{
		"id":"worker","agent":"aidash.writer-translator@1.0.0","model":"model@1.0.0",
		"why":"The writer can check the translation."
	}]);
	let (status, posted) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology/requests", scenario.thread),
		json!({"expected_revision":1,"document":team,"changes":[],
            "reason":"Check the translation.","summary":"Switch to the writer."}),
	)
	.await;
	assert_eq!(status, 200, "{posted}");
	json!({"document":team.to_string(),"revision":1,"request":posted["message_id"]})
}

async fn apply_team(scenario: &Scenario, input: Value) -> Value {
	let count = |run: &Run| {
		run.context
			.events()
			.filter(|event| {
				matches!(event,
					aidash_domain::context::ContextEvent::Tool { call, .. } if call.name == "topology_apply"
				)
			})
			.count()
	};
	let previous = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, scenario.run)
			.await
	})
	.await
	.unwrap();
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(call("topology_apply", input));
	let applied = scenario
		.advance_until(|run| count(run) > count(&previous))
		.await;
	super::root_tool_result(&applied, "topology_apply").unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn a_direct_team_must_explain_replacing_the_recommended_agent(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut book = publishable_playbook();
	book["tasks"][0]["topology"]["participants"][0]["ref"] =
		json!("aidash.general-assistant@1.0.0");
	let mut team = book["tasks"][0]["topology"].clone();
	team["participants"] = document()["participants"].clone();
	let reason = "The research Agent can check these sources.";
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call("topology_apply", json!({"document":team.to_string()})),
			call(
				"topology_apply",
				json!({"document":team.to_string(),
				"departure_reasons":{"seat_replaced:main/worker":reason}}),
			),
			call("work_handoff", json!({"instruction":"Check the report."})),
		],
		Start::Playbook(book, false),
	)
	.await;
	let run = scenario.advance_until(|run| run.recovery.team_wait).await;
	assert!(run.context.events().any(|event| matches!(event,
		aidash_domain::context::ContextEvent::Tool { call, result, .. }
			if call.name == "topology_apply"
				&& super::receipt(result)["violations"][0]["path"] == "/departure_reasons/seat_replaced:main/worker"
	)));
	let card = scenario.card().await;
	assert_eq!(card["topology"]["revision"], 1, "{card}");
	let view = &card["task_plan"]["playbooks"];
	assert_eq!(view["departures"][0]["key"], "seat_replaced:main/worker");
	assert_eq!(view["departures"][0]["reason"], reason);
	assert_eq!(view["tasks"], json!([]));

	let mut input = request_writer(&scenario, team).await;
	let refused = apply_team(&scenario, input.clone()).await;
	assert_eq!(
		refused["violations"][0]["code"], "departure_reason_required",
		"{refused}"
	);
	assert_eq!(
		refused["violations"][0]["path"],
		"/departure_reasons/seat_replaced:main/worker"
	);
	let card = scenario.card().await;
	assert_eq!(card["topology"]["revision"], 1, "{card}");
	assert_eq!(
		card["task_plan"]["playbooks"]["departures"][0]["reason"],
		reason
	);

	let fresh = "Use the writer for translation review.";
	input["departure_reasons"] = json!({"seat_replaced:main/worker":fresh});
	let changed = apply_team(&scenario, input.clone()).await;
	assert_eq!(changed["revision"], 2, "{changed}");
	let card = scenario.card().await;
	assert_eq!(
		card["topology"]["document"]["participants"][0]["agent"],
		"aidash.writer-translator@1.0.0"
	);
	assert_eq!(
		card["task_plan"]["playbooks"]["departures"][0]["reason"],
		fresh
	);

	let repeated = apply_team(
		&scenario,
		json!({"document":input["document"],"revision":2}),
	)
	.await;
	assert!(repeated["revision"].is_number(), "{repeated}");
	assert_eq!(
		scenario.card().await["task_plan"]["playbooks"]["departures"][0]["reason"],
		fresh
	);
}

#[rstest::rstest]
#[case("topology_apply", "allow_once")]
#[case("topology_apply", "deny")]
#[case("task_plan_apply", "allow_once")]
#[case("task_plan_apply", "deny")]
#[tokio::test]
async fn playbook_open_person_seat_needs_requester_confirmation(
	#[case] tool: &str,
	#[case] decision: &str,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let mut book = one_task_playbook(agent_seat());
	let task = &mut book["tasks"][0];
	let team = &mut task["topology"];
	team["participants"].as_array_mut().unwrap().push(
		json!({"id":"reviewer","kind":"person","description":"Review the report.","why":"Reviews."}),
	);

	team["threads"] = json!([{"id":"review","participants":["worker","reviewer"],"writers":["worker","reviewer"],"ask":[],"pass":[],"why":"Review."}]);
	let mut planned = task.clone();
	planned["topology"]["participants"] = json!([{"id":"worker","agent":"research@1.0.0","why":"Checks the report."},{"id":"reviewer","person":"requester","why":"Reviews."}]);
	planned["approvals"] = json!([]);
	let document = if tool == "task_plan_apply" {
		json!({"revision":0,"operations":[{"operation":"append","task":planned}]})
	} else {
		planned["topology"].clone()
	};
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			call(tool, json!({"document":document.to_string()})),
			call(
				"human_request",
				json!({"kind":"QUESTION","prompt":"Continue?"}),
			),
		],
		Start::Playbook(book, false),
	)
	.await;
	let waiting = scenario
		.advance_until(|run| common::awaited_tool_call(run).is_some())
		.await;
	let (approval, pending) = common::awaited_tool_call(&waiting).unwrap();
	assert_eq!(pending.name, tool);
	assert_eq!(pending.arguments["document"], document.to_string());
	let applied = |card: &Value| {
		if tool == "task_plan_apply" {
			card["task_plan"]["plan"]["entries"]["main"].is_object()
		} else {
			card["topology"]["document"].is_object()
		}
	};
	assert!(!applied(&scenario.card().await));
	let (status, response) =
		common::decide_tool_call(&scenario.app, &scenario.token, approval, decision).await;
	assert_eq!(status, 200, "{response}");
	if decision == "deny" {
		scenario
			.advance_until(|run| used_tool(run, "human_request"))
			.await;
	} else {
		scenario
			.advance_until(|run| run.recovery.team_wait || used_tool(run, tool))
			.await;
	}
	let card = scenario.card().await;
	assert_eq!(applied(&card), decision == "allow_once", "{card}");
	if decision == "allow_once" {
		let view = &card["task_plan"]["playbooks"];
		assert_eq!(view["departures"], json!([]), "{card}");
		assert_eq!(view["seat_filled"][0]["key"], "seat_filled:main/reviewer");
		assert_eq!(
			view["seat_filled"][0]["seat"],
			json!({"kind":"person","ref":"requester"})
		);
	}
}

#[rstest::rstest]
#[case("0.1.3")]
#[case("0.1.4")]
#[case("0.1.5")]
#[case("0.1.6")]
#[tokio::test]
async fn a_pinned_conductor_resumes_with_a_migrated_playbook(
	#[case] version: &str,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("topology_search", json!({"query":"report"})),
			call(
				"goal_propose",
				json!({"goal":"Check the report.","saved_topology":{"id":"report-team","version":"1.0.0"}}),
			),
		],
		Start::Conductor(document()),
	)
	.await;
	scenario.pin_conductor(version).await;
	let run = scenario.advance_until(|r| r.recovery.team_wait).await;
	let result = super::root_tool_result(&run, "topology_search").unwrap();
	assert_eq!(result["topologies"][0]["id"], "report-team", "{result}");
	assert!(
		result["topologies"][0]["note"]
			.as_str()
			.unwrap()
			.contains("Reference material")
	);
	let card = scenario.card().await;
	assert_eq!(card["task_plan"]["playbooks"]["use"], "adapted", "{card}");
	assert_eq!(
		card["topology"]["document"]["participants"],
		document()["participants"]
	);
	assert_eq!(card["task_plan"]["playbooks"]["departures"], json!([]));

	let input = request_writer(&scenario, document()).await;
	let changed = apply_team(&scenario, input).await;
	assert_eq!(changed["revision"], 2, "{version}: {changed}");
	let card = scenario.card().await;
	assert_eq!(
		card["topology"]["document"]["participants"][0]["agent"],
		"aidash.writer-translator@1.0.0"
	);
	let departures = &card["task_plan"]["playbooks"]["departures"];
	assert_eq!(departures[0]["key"], "seat_replaced:main/worker", "{card}");
	assert_eq!(
		departures[0]["reason"],
		"The writer can check the translation."
	);
}

#[rstest::rstest]
#[tokio::test]
async fn host_playbook_apply_accepts_a_group_larger_than_a_tool_document(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// Cross the tool document limit without exceeding the 64,000-byte
	// description limit for any individual Task the host creates.
	let mut book = one_task_playbook(agent_seat());
	let mut task = book["tasks"][0].clone();
	task["deliverable"] = json!("x".repeat(48 * 1024));
	let tasks: Vec<_> = (0..6)
		.map(|index| {
			let mut entry = task.clone();
			entry["id"] = json!(format!("review-{index}"));
			entry
		})
		.collect();
	assert!(
		serde_json::to_vec(&tasks).unwrap().len() > aidash_domain::topology::MAX_DOCUMENT_BYTES
	);
	book["tasks"] = json!(tasks);
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![call("goal_propose", json!({"goal":"Check the report."}))],
		Start::Playbook(book, true),
	)
	.await;
	let run = scenario.advance_until(|r| r.recovery.team_wait).await;
	assert!(!used_tool(&run, "task_plan_apply"));
	let card = scenario.card().await;
	let entries = card["task_plan"]["plan"]["entries"].as_object().unwrap();
	assert_eq!(entries.len(), tasks.len());
	for task in tasks {
		assert_eq!(
			entries[task["id"].as_str().unwrap()]["execution"],
			"running"
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn an_adapted_playbook_needs_reasons_for_omissions_before_finishing(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let explain = |reason: &str| {
		call(
			"task_plan_apply",
			json!({
			"document":json!({"revision":0,"operations":[]}).to_string(),
			"departure_reasons":{"task_removed:report-team.main":reason,"task_removed:report-team.check":"The requester waived the second check."}
			}),
		)
	};
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![
			call("goal_propose", json!({"goal":"Check the report."})),
			say("The requester cancelled both checks."),
			explain(&"x".repeat(501)),
			explain("The report was withdrawn."),
		],
		Start::Playbook(two_task_playbook(), false),
	)
	.await;
	let run=scenario.advance_until(|run|run.context.events().filter(|event|matches!(event,aidash_domain::context::ContextEvent::Tool{call,..} if call.name=="task_plan_apply")).count()==2).await;
	assert!(run.context.events().any(|event|matches!(event,aidash_domain::context::ContextEvent::GoalFeedback{notice: aidash_domain::agent_result::GoalNotice::PlaybookReasonsOwed{keys,..}} if ["task_removed:report-team.main","task_removed:report-team.check"].iter().all(|owed|keys.iter().any(|key|key==owed)))));
	assert!(run.context.events().any(|event|matches!(event,aidash_domain::context::ContextEvent::Tool{result,..} if result.to_string().contains("500"))));
	let card = scenario.card().await;
	let view = &card["task_plan"]["playbooks"];
	assert_eq!(
		view["departures"][0]["reason"], "The report was withdrawn.",
		"{card}"
	);
	assert_eq!(
		view["departures"][1]["key"],
		"task_removed:report-team.check"
	);
	assert_eq!(view["tasks"], json!([]));
}
