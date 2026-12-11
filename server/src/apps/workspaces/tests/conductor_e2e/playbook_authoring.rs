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
	scenario
		.responses
		.lock()
		.unwrap()
		.push_back(call("playbook_draft", texts));
	let run = scenario
		.advance_until(|run| root_tool_result(run, "playbook_draft").is_some())
		.await;
	root_tool_result(&run, "playbook_draft").unwrap().clone()
}

#[rstest::rstest]
#[tokio::test]
async fn playbook_draft_saves_the_plan_as_an_unapproved_definition(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let scenario = planned(&fixture).await;
	let (status, pending) = request(&scenario, "First draft name").await;
	assert_eq!((status, pending), (202, json!({"pending":true})));
	let (status, pending) = request(&scenario, "Reusable report review").await;
	assert_eq!((status, pending), (202, json!({"pending":true})));
	assert!(scenario.card().await["task_plan"].get("draft").is_none());
	let result = run_tool(&scenario, draft_text("Review reports of this kind.")).await;
	let id = result["id"].as_str().unwrap_or_else(|| panic!("{result}"));
	assert_eq!(result["version"], "1.0.0");
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let entry = scenario
		.runtime
		.registry
		.get(&tenant, id, "1.0.0")
		.await
		.unwrap();
	assert_eq!(entry.name["en"], "Reusable report review");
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
	let plan: aidash_domain::topology::task_plan::ActivePlan =
		serde_json::from_value(scenario.card().await["task_plan"]["plan"].clone()).unwrap();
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
						content.contains("Saved Playbook draft Reusable report review")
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
	assert_eq!(result["violations"][0]["code"], "copied_text", "{result}");
	assert_eq!(result["violations"][0]["path"], "/description", "{result}");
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
