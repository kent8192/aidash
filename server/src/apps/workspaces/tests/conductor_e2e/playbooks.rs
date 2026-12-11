//! #1497 E2E: Playbooks at Thread start and on a Duty (part 1).
//!
//! A person chooses one Playbook as written, or one to three adapted. As
//! written with one Task is exactly the saved-Topology path; several Tasks are
//! refused until the host path of part 2 lands.
#![allow(unused_imports)]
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
			"shape": {"one": "worker", "why": "One Agent checks the report."},
			"threads": [],
			"entry_points": ["worker"],
			"exit_points": ["worker"],
			"why_entry_exit": "The Agent checks the report and returns it."
		}
	})
}

fn one_task_playbook(seat: Value) -> Value {
	json!({
		"description": "Check a report and cite every claim.",
		"tasks": [one_seat_task(seat)]
	})
}

/// Two independent Tasks.
#[allow(dead_code)]
fn two_task_playbook() -> Value {
	let mut config = one_task_playbook(agent_seat());
	config["tasks"].as_array_mut().unwrap().push(json!({
		"id": "check",
		"deliverable": "An independent check.",
		"completion_criteria": "The check finds no unsupported claim.",
		"topology": {
			"participants": [{"id": "worker", "kind": "agent", "ref": "research@1.0.0", "why": "Checks again."}],
			"shape": {"one": "worker", "why": "One Agent checks again."},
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
		json!({"node":node,"approvals":[{"entry":reference,"expected_revision":0,"enabled":true}]}),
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

// ------------------------------------------------------------- Recall

/// Publish one locally registered Playbook so a Recall can name it.
async fn publish_source(
	app: &common::TestApplication,
	token: &str,
	id: &str,
	package_id: &str,
) -> Value {
	let (status, package) = common::post(
		app,
		token,
		"/api/marketplace/packages",
		json!({
			"source": {"id": id, "version": "1.0.0"},
			"package_id": package_id,
			"author": "test",
			"idempotency_key": Uuid::new_v4(),
		}),
	)
	.await;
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
	let package = publish_source(&team.app, &team.token, "duty-team", "duty-package").await;
	recall_package(&fixture, &package, "The team changed.").await;

	let (status, body) = start_thread(&team, json!([team.reference]), "as_written").await;

	assert_eq!(status, 400, "{body}");
	assert!(
		body.to_string().contains("PLAYBOOK_RECALLED"),
		"the refusal names the Recall: {body}"
	);
	assert!(
		body.to_string().contains("The team changed."),
		"the refusal names the reason: {body}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_running_thread_continues_after_its_playbook_is_recalled(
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
	scenario.advance_until(|run| run.recovery.team_wait).await;
	let package = publish_source(
		&scenario.app,
		&scenario.token,
		"report-team",
		"report-package",
	)
	.await;
	recall_package(&fixture, &package, "No longer suitable.").await;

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
	let team = saved_team(&fixture).await;
	let duty = team.duty(json!({})).await;
	let package = publish_source(&team.app, &team.token, "duty-team", "duty-package").await;
	recall_package(&fixture, &package, "The team changed.").await;

	let (status, read) = common::get(&team.app, &team.token, &format!("/api/duties/{duty}")).await;

	assert_eq!(status, 200, "{read}");
	assert_eq!(read["halt"], "playbook_unusable", "{read}");
	assert!(
		read["halt_reason"]
			.as_str()
			.is_some_and(|reason| reason.starts_with("PLAYBOOK_RECALLED")),
		"the halt carries the refusal text: {read}"
	);
	// A Duty that still reaches its start is refused there.
	let (status, refused) = common::post(
		&team.app,
		&team.token,
		&format!("/api/duties/{duty}/run-now"),
		json!({}),
	)
	.await;
	assert_ne!(status, 200, "{refused}");
}

// ------------------------------------------------- the plan view's wire

#[rstest::rstest]
#[tokio::test]
async fn the_plan_view_and_kanban_card_pin_the_playbooks_object(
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
	scenario.advance_until(|run| run.recovery.team_wait).await;

	let (status, card) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/topology", scenario.thread),
	)
	.await;
	assert_eq!(status, 200, "{card}");
	let expected = json!({
		"use": "as_written",
		"items": [{"id": "report-team", "version": "1.0.0", "name": "Review"}],
		"departures": [],
		"seat_filled": [],
		// A one-Task Playbook handed to the Thread's own team is not a Task
		// Plan entry, so its Task is listed as not started (contract section 4).
		"tasks": [{"playbook": {"id": "report-team", "version": "1.0.0"},
			"task": "worker", "status": "not_started"}],
	});
	assert_eq!(card["task_plan"]["playbooks"], expected, "{card}");

	let (status, kanban) =
		common::get(&scenario.app, &scenario.token, "/api/nodes/acme/kanban").await;
	assert_eq!(status, 200, "{kanban}");
	let row = kanban["cards"]
		.as_array()
		.unwrap()
		.iter()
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
	// A Playbook whose only seat recommends a Built-in Agent needs no Listing
	// dependency, so it can be published on its own.
	let config = one_task_playbook(json!({
		"id": "writer",
		"kind": "agent",
		"ref": "aidash.writer-translator@1.0.0",
		"why": "Checks the report."
	}));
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
	assert_eq!(result["playbooks"], json!([]), "{result}");
}

// ------------------------------------------------ several Tasks as written

/// `a`, `b` and `c`, each depending on the confirmed result of the one before.
fn chain_playbook() -> Value {
	let mut tasks = Vec::new();
	let mut previous: Option<&str> = None;
	for id in ["a", "b", "c"] {
		let mut task = one_seat_task(agent_seat());
		task["id"] = json!(id);
		if let Some(producer) = previous {
			task["dependencies"] = json!([{
				"producer": producer,
				"result": "signed report",
				"confirmed_by": {"exit_point": "worker"}
			}]);
		}
		tasks.push(task);
		previous = Some(id);
	}
	json!({"description": "Check a report in three steps.", "tasks": tasks})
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
#[tokio::test]
async fn a_three_task_playbook_runs_in_order_without_a_task_plan_apply(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = Scenario::start(
		&fixture,
		false,
		vec![call("goal_propose", json!({"goal":"Check the report."}))],
		Start::Playbook(chain_playbook(), true),
	)
	.await;
	script_plan_participant(&scenario, "The step is done.", Some("signed report"));
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
	loop {
		let card = scenario.card().await;
		let entries = &card["task_plan"]["plan"]["entries"];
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
	let run = scenario
		.runtime
		.store
		.run(&TEST_FIXTURE, scenario.run)
		.await
		.unwrap();
	assert!(
		!used_tool(&run, "task_plan_apply"),
		"the host committed every Task"
	);
}

/// The Conductor's own change to a Thread running as written is refused until
/// it gives `left_as_written`; accepting it turns the Thread into an adapted one.
#[rstest::rstest]
#[tokio::test]
async fn taking_over_a_thread_running_as_written_needs_left_as_written(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let change = |reasons: Value| {
		let mut task = one_seat_task(agent_seat());
		task["id"] = json!("extra");
		task["deliverable"] = json!("An extra check.");
		let document =
			json!({"revision": 1, "operations": [{"operation": "append", "task": task}]});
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
				change(json!({
					"left_as_written": "The requester asked for one more check.",
					"task_added:extra": "The extra check was asked for."
				})),
			),
		],
		Start::Playbook(chain_playbook(), true),
	)
	.await;
	script_plan_participant(&scenario, "The step is done.", Some("signed report"));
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
	let run = scenario
		.runtime
		.store
		.run(&TEST_FIXTURE, scenario.run)
		.await
		.unwrap();
	let first = scenario
		.requests
		.lock()
		.unwrap()
		.iter()
		.any(|request| request.to_string().contains("left_as_written"));
	assert!(first, "the first refusal named left_as_written");
	assert!(used_tool(&run, "task_plan_apply"));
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
		task["deliverable"] = json!("A different deliverable.");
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
	script_plan_participant(&scenario, "The step is done.", Some("signed report"));
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	let card = loop {
		let card = scenario.card().await;
		if !card["task_plan"]["playbooks"]["departures"]
			.as_array()
			.is_none_or(Vec::is_empty)
		{
			break card;
		}
		assert!(tokio::time::Instant::now() < deadline, "{card}");
		tick(&worker).await;
	};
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
	let refusal = scenario
		.requests
		.lock()
		.unwrap()
		.iter()
		.any(|request| request.to_string().contains("departure_reason_required"));
	assert!(refusal, "the first apply named the missing reason");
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
		// The last one stays unapproved.
		if index < 6 {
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
		found.iter().all(|entry| entry["id"] != "report-6"),
		"{result}"
	);
}

struct SavedTeamAccess<'a> {
	app: &'a common::TestApplication,
	token: &'a str,
}
