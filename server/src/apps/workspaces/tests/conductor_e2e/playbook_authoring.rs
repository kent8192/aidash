use super::playbooks::{chain_playbook, script_playbook_workers};
use super::*;

const TASK_IDS: [&str; 3] = ["a", "b", "c"];

async fn planned(fixture: &common::ApplicationFixture) -> Scenario {
	let mut playbook = chain_playbook(json!({"exit_point":"worker"}));
	playbook["tasks"][0]["deliverable"] = json!("This run's private report");
	let scenario = Scenario::start(
		fixture,
		false,
		vec![call("goal_propose", json!({"goal":"Check the report."}))],
		Start::Playbook(playbook, true),
	)
	.await;
	script_playbook_workers(&scenario);
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
	loop {
		let card = scenario.card().await;
		let entries = &card["task_plan"]["plan"]["entries"];
		if TASK_IDS.iter().all(|id| entries[*id].is_object()) {
			assert_eq!(
				entries["a"]["task"]["deliverable"],
				"This run's private report"
			);
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{card}");
		tick(&worker).await;
	}
	scenario
}

fn draft_text(description: &str) -> Value {
	json!({
		"description":description,
		"tasks":TASK_IDS.map(|id| json!({"id":id,"deliverable":"An audited report.","completion_criteria":"Each claim has evidence."})),
		"seats":TASK_IDS.map(|id| json!({"task":id,"seat":"worker","why":"Review the evidence for each claim."})),
	})
}

#[rstest::rstest]
#[tokio::test]
async fn an_ended_conducted_thread_refuses_a_playbook_draft_without_reopening_work(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = planned(&fixture).await;
	let worker = Harness {
		federation: scenario.runtime.clone(),
	};
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	loop {
		let card = scenario.card().await;
		if card["task_plan"]["plan"]["entries"]["c"]["execution"] == "finished" {
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{card}");
		tick(&worker).await;
	}
	scenario.responses.lock().unwrap().extend([
		say("All three stages checked the evidence."),
		say(r#"{"verdict":"met","reason":"All three Tasks returned their checks."}"#),
	]);
	let ended = scenario.until(RunPhase::Completed).await;
	let snapshot = || async {
		sqlx::query_as::<_, (Option<chrono::DateTime<chrono::Utc>>, i64, Value, i64, i64)>(
			"SELECT closed_at, revision, task_plan, \
			 (SELECT count(*) FROM tasks WHERE thread_id = threads.id), \
			 (SELECT count(*) FROM messages WHERE thread_id = threads.id) \
			 FROM threads WHERE id = $1",
		)
		.bind(scenario.thread)
		.fetch_one(scenario.runtime.store.pool.fixture_driver())
		.await
		.unwrap()
	};
	let before = snapshot().await;
	assert!(before.0.is_some());
	let (status, body) = request(&scenario, "Review from ended work").await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(
		body["error"],
		"The Thread has ended and the draft could not be written."
	);
	assert_eq!(snapshot().await, before);
	let after = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, ended.id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(after.phase(), RunPhase::Completed);
}

#[rstest::rstest]
#[tokio::test]
async fn a_legacy_conductor_refuses_a_playbook_draft_without_a_notice(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = planned(&fixture).await;
	// The fixture starts the current built-in. Pin the recorded Root Run to
	// the earlier declaration to exercise admission before any further turn.
	scenario
		.pin_conductor(aidash_domain::tool::conductor::INTAKE_VERSION)
		.await;
	let (status, body) = request(&scenario, "Review from a legacy Conductor").await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(
		body["error"],
		"This Thread uses Conductor 0.1.4. It cannot write a Playbook draft."
	);
	let notices: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM messages WHERE thread_id = $1 AND idempotency_key LIKE 'team-notice:playbook-draft:%'",
	)
	.bind(scenario.thread)
	.fetch_one(scenario.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(notices, 0);
}

async fn request(scenario: &Scenario, name: &str) -> (u16, Value) {
	let revision = scenario.card().await["task_plan"]["plan"]["revision"].clone();
	common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/drafts", scenario.thread),
		json!({"revision":revision,"name":name,"description":"The requester uses the existing form."}),
	)
	.await
}

async fn run_tool(scenario: &Scenario, texts: Value) -> Value {
	{
		let mut responses = scenario.responses.lock().unwrap();
		responses.push_back(call("capability_load", json!({"alias": "playbook_draft"})));
		responses.push_back(call("playbook_draft", texts));
	}
	let run = scenario
		.advance_until(|run| root_tool_result(run, "playbook_draft").is_some())
		.await;
	root_tool_result(&run, "playbook_draft").unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn playbook_draft_saves_the_plan_as_an_unapproved_definition(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = planned(&fixture).await;
	let private_name = "私".repeat(80);
	scenario.followup(&private_name).await;
	let (status, refusal) = request(&scenario, &private_name).await;
	assert_eq!(status, 400, "{refusal}");
	assert_eq!(refusal["violations"][0]["path"], "/name");
	assert_eq!(refusal["violations"][0]["code"], "copied_text");
	let notices: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM messages WHERE thread_id = $1 AND idempotency_key LIKE 'team-notice:playbook-draft:%'",
	)
	.bind(scenario.thread)
	.fetch_one(scenario.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(notices, 0);
	let (status, pending) = request(&scenario, "First draft name").await;
	assert_eq!((status, pending), (202, json!({"pending":true})));
	let (status, refusal) = request(&scenario, "Reusable report review").await;
	assert_eq!(status, 409, "{refusal}");
	assert!(scenario.card().await["task_plan"].get("draft").is_none());
	let result = run_tool(&scenario, draft_text("Review reports of this kind.")).await;
	let id = result["id"].as_str().unwrap_or_else(|| panic!("{result}"));
	assert_eq!(result["version"], "1.0.0");
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let entry = aidash_server::database::test_root(async |outside| {
		scenario
			.runtime
			.registry
			.get(outside, &tenant, id, "1.0.0")
			.await
	})
	.await
	.unwrap();
	assert_eq!(entry.name["en"], "First draft name");
	assert_eq!(entry.kind, "playbook");
	let tasks = entry.config["tasks"].as_array().unwrap();
	assert_eq!(
		tasks
			.iter()
			.map(|task| task["id"].as_str().unwrap())
			.collect::<Vec<_>>(),
		TASK_IDS
	);
	let mut structural = tasks.clone();
	for task in &mut structural {
		task.as_object_mut().unwrap().remove("deliverable");
		task.as_object_mut().unwrap().remove("completion_criteria");
		task["topology"]["participants"][0]["why"] = json!("");
	}
	let mut plan = scenario.card().await["task_plan"]["plan"].take();
	// The owner's Card adds member outcomes to each entry (#1521).
	// The draft is derived from the underlying plan.
	for entry in plan["entries"].as_object_mut().unwrap().values_mut() {
		assert!(
			entry
				.as_object_mut()
				.unwrap()
				.remove("members")
				.unwrap()
				.is_array()
		);
	}
	let plan: aidash_domain::topology::task_plan::ActivePlan =
		serde_json::from_value(plan).unwrap();
	assert_eq!(
		json!({"tasks":structural}),
		json!(aidash_domain::playbook::draft_structure(&plan).unwrap())
	);
	assert!(!entry.config.to_string().contains("Check the report."));
	assert!(
		!entry
			.config
			.to_string()
			.contains("This run's private report")
	);
	let (status, hidden) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/registry/{id}/1.0.0"),
	)
	.await;
	assert_eq!(status, 403, "{hidden}");
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, review) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/authorization/acme/catalog/review?node={node}&entry=playbook/{id}@1.0.0"),
	)
	.await;
	assert_eq!(status, 200, "{review}");
	let item = review["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|i| i["reference"]["id"] == id)
		.unwrap();
	assert_eq!(item["reference"]["version"], "1.0.0");
	assert_eq!(item["playbook"], entry.config);
	assert_eq!(
		item["digest"],
		aidash_domain::registry::rules::digest(&json!(entry))
	);
	let event: Value = sqlx::query_scalar(
		"SELECT data FROM events WHERE thread_id = $1 AND kind = 'playbook.draft_saved'",
	)
	.bind(scenario.thread)
	.fetch_one(scenario.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(event, result);
	let has_pending: bool =
		sqlx::query_scalar("SELECT task_plan ? 'draft' FROM threads WHERE id = $1")
			.bind(scenario.thread)
			.fetch_one(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert!(!has_pending);
	let (status, history) = common::get(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/message-history", scenario.thread),
	)
	.await;
	assert_eq!(status, 200, "{history}");
	assert!(
		history["messages"]
			.as_array()
			.unwrap()
			.iter()
			.any(|message| {
				message["message"]["content"]
					.as_str()
					.is_some_and(|content| {
						content.contains("Saved Playbook draft First draft name")
							&& content.contains(id)
					})
			}),
		"{history}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn playbook_draft_refuses_copied_thread_text_without_creating_a_definition(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = planned(&fixture).await;
	let copied = "This approved report names the quarterly figures and the people who signed off on every one of them.";
	let (status, body) = common::post(
		&scenario.app,
		&scenario.token,
		&format!("/api/threads/{}/channel-messages", scenario.thread),
		json!({"content":copied,"idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, pending) = request(&scenario, "Private report draft").await;
	assert_eq!((status, pending), (202, json!({"pending":true})));
	let result = run_tool(&scenario, draft_text(copied)).await;
	let violations = result["error"].as_str().expect("quoted violations");
	assert!(violations.contains("copied_text"), "{result}");
	assert!(violations.contains("/description"), "{result}");
	let count: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM registry WHERE tenant = 'acme' AND kind = 'playbook' AND metadata #>> '{name,en}' = 'Private report draft'",
	).fetch_one(scenario.runtime.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(count, 0);
	let has_pending: bool =
		sqlx::query_scalar("SELECT task_plan ? 'draft' FROM threads WHERE id = $1")
			.bind(scenario.thread)
			.fetch_one(scenario.runtime.store.pool.fixture_driver())
			.await
			.unwrap();
	assert!(has_pending);
}

#[rstest::rstest]
#[tokio::test]
async fn a_name_copied_after_admission_releases_the_draft_for_a_corrected_save(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = planned(&fixture).await;
	let name = "x".repeat(80);
	let (status, pending) = request(&scenario, &name).await;
	assert_eq!(status, 202, "{pending}");
	scenario.followup(&name).await;
	let result = run_tool(&scenario, draft_text("Check a report.")).await;
	assert!(
		result["error"]
			.as_str()
			.unwrap_or_default()
			.contains("/name"),
		"{result}"
	);
	assert!(result.get("id").is_none());
	let (status, pending) = request(&scenario, "General report review").await;
	assert_eq!(status, 202, "{pending}");
	{
		let mut responses = scenario.responses.lock().unwrap();
		responses.push_back(call("capability_load", json!({"alias": "playbook_draft"})));
		responses.push_back(call("playbook_draft", draft_text("Check a report.")));
	}
	let run = scenario
		.advance_until(|run| {
			root_tool_result(run, "playbook_draft").is_some_and(|out| out["id"].is_string())
		})
		.await;
	assert_eq!(
		root_tool_result(&run, "playbook_draft").unwrap()["name"],
		"General report review"
	);
}
