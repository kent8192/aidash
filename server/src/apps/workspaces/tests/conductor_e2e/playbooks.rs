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

/// Two independent Tasks, which cannot be run as written yet.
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
async fn as_written_with_several_tasks_is_refused_for_now(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let team = saved_team(&fixture).await;
	let reference = register_playbook(&team, "two-task-team", two_task_playbook()).await;
	approve_playbook(&team, &reference).await;

	let (status, body) = start_thread(&team, json!([reference]), "as_written").await;

	assert_eq!(status, 400, "{body}");
	assert!(
		body.to_string()
			.contains("several Tasks cannot be used as written"),
		"the refusal names the reason: {body}"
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
