//! Run control and human answers through the registered HTTP routes.
use super::execution_fixtures::{ExecutionFixture, execution};
use crate::endpoint::{assert_json, assert_json_rejection, subject};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::apps::execution::models::HumanRequest;
use aidash_server::apps::identity::models::AuthorizationExecution;
use aidash_server::database::test_root;
use aidash_server::{domain::Run, harness::Harness};
use reinhardt::db::orm::Model;
use reinhardt::query::ExprTrait as _;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

async fn claim(execution: &ExecutionFixture) -> Run {
	assert_json(
		execution
			.subject
			.post(
				&format!("/api/tasks/{}/claim", execution.task),
				&json!({"revision": 0, "agent": {"id": "research", "version": "1.0.0"}}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	aidash_server::database::test_root(async |outside| {
		execution
			.app
			.runtime
			.store
			.runs(outside, &TEST_FIXTURE)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == execution.task)
	.unwrap()
}

#[rstest]
#[tokio::test]
async fn external_agent_history_round_trips_under_run_visibility(
	#[future] execution: ExecutionFixture,
) {
	let mut execution = Box::pin(execution).await;
	let run = claim(&execution).await;
	let exchange = Uuid::new_v4();
	let list = format!("/api/executions/{}/external-agent-history", run.id);
	let details = format!("{list}/{exchange}");
	let record = |sequence, source, method, payload| {
		json!({
			"actor": "external_agent", "source": source, "sequence": sequence,
			"observed_at_unix_ms": 1780000000000i64, "session_id": "draft-slides",
			"method": method, "payload": payload,
		})
	};
	let report = json!({"records": [
		record(1, "client", "session/prompt", json!({"phase": "queued", "prompt": [{"type": "text", "text": "Draft slides"}]})),
		record(2, "live", "session/update", json!({"sessionUpdate":"agent_message_chunk", "content":{"type":"text", "text":"Slides ready"}})),
		record(3, "live", "session/update", json!({"sessionUpdate":"tool_call", "toolCallId":"render", "rawInput":{"format":"slides"}, "rawOutput":{"stdout":"ok\0"}})),
		record(4, "live", "session/prompt", json!({"phase":"response", "stopReason":"end_turn"})),
	]});
	let reader = &execution.subject;
	assert_json(reader.get(&details).await.unwrap(), 404);
	assert_json(
		execution
			.app
			.deployment_administrator
			.put(&details, &report, "json")
			.await
			.unwrap(),
		403,
	);
	let mut out_of_order = report.clone();
	out_of_order["records"][0]["sequence"] = json!(2);
	assert_json(
		reader.put(&details, &out_of_order, "json").await.unwrap(),
		400,
	);
	for _ in 0..2 {
		assert_json(reader.put(&details, &report, "json").await.unwrap(), 200);
	}
	let mut conflicting = report.clone();
	conflicting["records"][3]["payload"]["stopReason"] = json!("cancelled");
	assert_json(
		reader.put(&details, &conflicting, "json").await.unwrap(),
		409,
	);

	let page = assert_json(reader.get(&list).await.unwrap(), 200);
	assert_eq!(page["exchanges"].as_array().unwrap().len(), 1);
	assert_eq!(page["exchanges"][0]["exchange_id"], exchange.to_string());
	assert_eq!(page["exchanges"][0]["record_count"], 4);
	assert!(page["exchanges"][0].get("records").is_none());
	assert!(page["exchanges"][0].get("history_truncated").is_none());
	assert!(page["next_before"].is_null());
	assert_eq!(
		assert_json(reader.get(&details).await.unwrap(), 200),
		report
	);

	// A managed exchange enters Task history before the isolated agent emits
	// ACP events. The requester's standalone reporter cannot attach those events.
	use reinhardt::query::{
		Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let managed = Uuid::new_v4();
	let insert = Query::insert()
		.into_table(Alias::new("core_operations"))
		.columns(
			[
				"id",
				"area_id",
				"run_id",
				"credential_id",
				"tenant",
				"principal",
				"request_key",
				"digest",
				"kind",
				"state",
				"epoch",
				"generation",
				"revision",
				"policy_revision",
				"subjects",
				"input",
				"result",
				"created_at",
			]
			.map(Alias::new),
		)
		.values_expr(vec![
			Expr::value(managed).into(),
			Expr::value(Uuid::new_v4()).into(),
			Expr::value(run.id).into(),
			Expr::value(Uuid::new_v4()).into(),
			Expr::value("acme").into(),
			Expr::value("alice").into(),
			Expr::value(managed.to_string()).into(),
			Expr::value("fixture").into(),
			Expr::value(aidash_domain::external_agent::TOOL).into(),
			Expr::value("running").into(),
			Expr::value(1_i64).into(),
			Expr::value(1_i64).into(),
			Expr::value(1_i64).into(),
			Expr::value(1_i64).into(),
			Expr::value(json!([])).into(),
			Expr::value(json!({"job": {"harness":"codex"}})).into(),
			Expr::value(json!({"status":"authentication_required"})).into(),
			Expr::value(chrono::Utc::now() + chrono::TimeDelta::seconds(1)).into(),
		])
		.unwrap()
		.to_string(PostgresQueryBuilder);
	sqlx::query(&insert)
		.execute(execution.app.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let page = assert_json(reader.get(&list).await.unwrap(), 200);
	let managed_id = managed.to_string();
	assert_eq!(page["exchanges"][0]["exchange_id"], managed_id);
	assert_eq!(page["exchanges"][0]["record_count"], 0);
	assert_eq!(page["exchanges"][0]["status"], "authentication_required");
	let managed_details = format!("{list}/{managed}");
	assert_eq!(
		assert_json(reader.get(&managed_details).await.unwrap(), 200),
		json!({"records":[]})
	);
	assert_json(
		reader.put(&managed_details, &report, "json").await.unwrap(),
		409,
	);
	let interrupted = Query::update()
		.table(Alias::new("core_operations"))
		.value(Alias::new("state"), Expr::value("uncertain"))
		.value(
			Alias::new("result"),
			Expr::value(json!({"status":"uncertain","history_truncated":true})),
		)
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(managed)))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&interrupted)
		.execute(execution.app.runtime.store.pool.fixture_driver())
		.await
		.unwrap();
	let page = assert_json(reader.get(&list).await.unwrap(), 200);
	assert_eq!(page["exchanges"][0]["status"], "uncertain");
	assert_eq!(page["exchanges"][0]["history_truncated"], true);
	let previous = assert_json(
		reader
			.get(&format!("{list}?before={managed}"))
			.await
			.unwrap(),
		200,
	);
	assert_eq!(
		previous["exchanges"][0]["exchange_id"],
		exchange.to_string()
	);

	let task_url = format!("/api/threads/{}/tasks", run.thread_id);
	let extraction = json!({
		"title":"Extract External Agent findings",
		"description":"Extract decisions and sources from the selected exchange.",
		"requirements":{"extract_external_agent_findings":{"run_id":run.id,"exchange_id":exchange}},
	});
	assert_json(
		reader.post(&task_url, &extraction, "json").await.unwrap(),
		409,
	);
	assert_json(
		reader
			.post(
				&format!("/api/executions/{}/control", run.id),
				&json!({"action":"cancel"}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let harness = Harness {
		federation: execution.app.runtime.clone(),
	};
	assert!(harness.worker_once().await.unwrap());
	assert_eq!(
		assert_json(reader.get(&details).await.unwrap(), 200),
		report
	);
	assert!(execution.provider.received.try_recv().is_err());

	let other_thread = assert_json(
		reader
			.post(
				"/api/threads",
				&json!({
					"title":"Outside the source Thread",
					"request":"Use this separate Thread",
					"target_kind":"node",
					"target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"},
				}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_json(
		reader
			.post(
				&format!(
					"/api/threads/{}/tasks",
					other_thread["id"].as_str().unwrap()
				),
				&extraction,
				"json",
			)
			.await
			.unwrap(),
		403,
	);
	let mut unknown_exchange = extraction.clone();
	unknown_exchange["requirements"]["extract_external_agent_findings"]["exchange_id"] =
		json!(Uuid::new_v4());
	assert_json(
		reader
			.post(&task_url, &unknown_exchange, "json")
			.await
			.unwrap(),
		404,
	);

	let follow_up = assert_json(
		reader.post(&task_url, &extraction, "json").await.unwrap(),
		200,
	);
	assert!(execution.provider.received.try_recv().is_err());
	assert_eq!(
		assert_json(reader.get(&details).await.unwrap(), 200),
		report
	);
	assert_json(
		reader
			.post(
				&format!("/api/tasks/{}/claim", follow_up["id"].as_str().unwrap()),
				&json!({"revision": follow_up["revision"], "agent":{"id":"research","version":"1.0.0"}}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let mut archived = report.clone();
	for _ in 0..8 {
		harness.worker_once().await.unwrap();
		archived = assert_json(reader.get(&details).await.unwrap(), 200);
		if archived.get("findings").is_some() {
			break;
		}
	}
	assert_eq!(archived["records"], report["records"]);
	assert_eq!(
		archived["findings"]["items"],
		json!([{"kind":"decision","text":"Use the completed slides.","records":[2]}]),
	);
	let provider_request = execution.provider.received.try_recv().unwrap();
	assert_eq!(
		provider_request["response_format"]["json_schema"]["name"],
		"external_agent_findings"
	);
	assert!(
		provider_request["messages"]
			.to_string()
			.contains("Slides ready")
	);
	assert_eq!(
		assert_json(
			reader
				.get(&format!("/api/executions/{}", run.id))
				.await
				.unwrap(),
			200
		)["run"]["phase"],
		"CANCELLED",
	);

	let mut policy = execution.policy;
	policy["subjects"]["bob"] = json!({"kind": "user"});
	crate::endpoint::replace_policy(&execution.app.runtime.store, "acme", policy.clone()).await;
	let collaborator = reinhardt::test::fixtures::api_client_from_url(&execution.app.server.url);
	let token =
		crate::endpoint::subject_credential(&execution.app.runtime.store, "acme", "bob").await;
	collaborator
		.set_header("Authorization", &format!("Bearer {token}"))
		.await
		.unwrap();
	assert_json(
		collaborator
			.get(&format!("/api/executions/{}", run.id))
			.await
			.unwrap(),
		403,
	);
	assert_json(collaborator.get(&details).await.unwrap(), 403);
	let new_exchange = format!("{list}/{}", Uuid::new_v4());
	assert_json(
		collaborator
			.put(&new_exchange, &report, "json")
			.await
			.unwrap(),
		403,
	);

	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-run-read", "effect":"deny", "subjects":{"any":true},
		"actions":["run.read"], "resources":{"kinds":["*"]},
	}));
	assert_json(
		execution
			.app
			.deployment_administrator
			.post(
				"/api/authorization/acme",
				&json!({"expected_revision":2,"bundle":policy}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_json(reader.get(&list).await.unwrap(), 403);
	assert_json(reader.get(&details).await.unwrap(), 403);
	assert_json(
		reader.post(&task_url, &extraction, "json").await.unwrap(),
		403,
	);
}

#[rstest]
#[tokio::test]
async fn human_request_list_defaults_to_pending_for_the_requested_run(
	#[future] execution: ExecutionFixture,
) {
	let execution = Box::pin(execution).await;
	let run = claim(&execution).await;
	let request = execution
		.app
		.runtime
		.store
		.human_request(
			&TEST_FIXTURE,
			&run,
			"QUESTION",
			"Which destination?",
			"list-question",
		)
		.await
		.unwrap();
	let page = assert_json(
		execution
			.subject
			.get(&format!("/api/human-requests?run={}", run.id))
			.await
			.unwrap(),
		200,
	);
	assert_eq!(page["items"].as_array().unwrap().len(), 1);
	assert_eq!(page["items"][0]["id"], request.id.to_string());
	assert!(page["next_cursor"].is_null());
	assert_json(
		execution
			.subject
			.get(&format!(
				"/api/human-requests?run={}&cursor=invalid",
				run.id
			))
			.await
			.unwrap(),
		400,
	);
	assert_json(
		execution
			.subject
			.get(&format!(
				"/api/human-requests?run={}&cursor={}",
				run.id,
				Uuid::new_v4()
			))
			.await
			.unwrap(),
		400,
	);
	assert_json(
		execution
			.subject
			.get(&format!("/api/human-requests?run={}", Uuid::new_v4()))
			.await
			.unwrap(),
		403,
	);
	assert_json(
		execution
			.app
			.deployment_administrator
			.get("/api/human-requests")
			.await
			.unwrap(),
		403,
	);
}

#[rstest]
#[tokio::test]
async fn task_run_list_returns_the_claimed_run_and_forbids_missing_tasks(
	#[future] execution: ExecutionFixture,
) {
	let execution = Box::pin(execution).await;
	let run = claim(&execution).await;
	let page = assert_json(
		execution
			.subject
			.get(&format!("/api/tasks/{}/executions", execution.task))
			.await
			.unwrap(),
		200,
	);
	assert_eq!(page["items"].as_array().unwrap().len(), 1);
	assert_eq!(page["items"][0]["id"], run.id.to_string());
	assert!(page["next_cursor"].is_null());
	assert_json(
		execution
			.subject
			.get(&format!("/api/tasks/{}/executions", Uuid::new_v4()))
			.await
			.unwrap(),
		403,
	);
	assert_json(
		execution
			.app
			.deployment_administrator
			.get(&format!("/api/tasks/{}/executions", execution.task))
			.await
			.unwrap(),
		403,
	);
}

#[rstest]
#[tokio::test]
async fn bounded_lists_enforce_current_thread_task_and_run_visibility(
	#[future] execution: ExecutionFixture,
) {
	let execution = Box::pin(execution).await;
	let run = claim(&execution).await;
	execution
		.app
		.runtime
		.store
		.human_request(
			&TEST_FIXTURE,
			&run,
			"QUESTION",
			"Private?",
			"private-request",
		)
		.await
		.unwrap();
	for index in 0..50 {
		execution
			.app
			.runtime
			.store
			.human_request(
				&TEST_FIXTURE,
				&run,
				"QUESTION",
				"Private?",
				&format!("private-{index}"),
			)
			.await
			.unwrap();
	}
	let mut policy = execution.policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-run-read","effect":"deny","subjects":{"any":true},"actions":["run.read"],"resources":{"kinds":["*"]}}));
	assert_json(
		execution
			.app
			.deployment_administrator
			.post(
				"/api/authorization/acme",
				&json!({"expected_revision":1,"bundle":policy.clone()}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let task_path = format!("/api/tasks/{}/executions", execution.task);
	let runs = assert_json(execution.subject.get(&task_path).await.unwrap(), 200);
	assert!(runs["items"].as_array().unwrap().is_empty());
	let requests = assert_json(
		execution.subject.get("/api/human-requests").await.unwrap(),
		200,
	);
	assert!(requests["items"].as_array().unwrap().is_empty());
	assert!(requests["next_cursor"].is_string());
	assert_json(
		execution
			.subject
			.get(&format!("/api/human-requests?run={}", run.id))
			.await
			.unwrap(),
		403,
	);
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-task-read","effect":"deny","subjects":{"any":true},"actions":["task.read"],"resources":{"kinds":["*"]}}));
	assert_json(
		execution
			.app
			.deployment_administrator
			.post(
				"/api/authorization/acme",
				&json!({"expected_revision":2,"bundle":policy.clone()}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_json(execution.subject.get(&task_path).await.unwrap(), 403);
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-thread-read","effect":"deny","subjects":{"any":true},"actions":["thread.read"],"resources":{"kinds":["*"]}}));
	assert_json(
		execution
			.app
			.deployment_administrator
			.post(
				"/api/authorization/acme",
				&json!({"expected_revision":3,"bundle":policy}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	// Each candidate's Thread is checked in turn (#664 decision 1), so the
	// 51 hidden requests still page by candidates and every page is empty.
	let requests = assert_json(
		execution.subject.get("/api/human-requests").await.unwrap(),
		200,
	);
	assert!(requests["items"].as_array().unwrap().is_empty());
	let cursor = requests["next_cursor"].as_str().unwrap();
	let rest = assert_json(
		execution
			.subject
			.get(&format!("/api/human-requests?cursor={cursor}"))
			.await
			.unwrap(),
		200,
	);
	assert!(rest["items"].as_array().unwrap().is_empty(), "{rest}");
	assert!(rest["next_cursor"].is_null());
	assert_json(
		execution
			.subject
			.get(&format!("/api/human-requests?cursor={}", Uuid::new_v4()))
			.await
			.unwrap(),
		400,
	);
}

#[rstest]
#[tokio::test]
async fn human_request_list_pages_past_fifty_requests(
	#[future] execution: ExecutionFixture,
	#[from(reinhardt::test::fixtures::http_client)] http_client: reqwest::Client,
) {
	let execution = Box::pin(execution).await;
	let run = claim(&execution).await;
	for index in 0..51 {
		execution
			.app
			.runtime
			.store
			.human_request(
				&TEST_FIXTURE,
				&run,
				"QUESTION",
				"Question",
				&format!("page-{index}"),
			)
			.await
			.unwrap();
	}
	let path = format!("/api/human-requests?run={}", run.id);
	let first = assert_json(execution.subject.get(&path).await.unwrap(), 200);
	let items = first["items"].as_array().unwrap();
	assert_eq!(items.len(), 50);
	let cursor = first["next_cursor"].as_str().unwrap();
	let second = assert_json(
		execution
			.subject
			.get(&format!("{path}&cursor={cursor}"))
			.await
			.unwrap(),
		200,
	);
	assert_eq!(second["items"].as_array().unwrap().len(), 1);
	assert!(second["next_cursor"].is_null());
	assert!(
		items
			.iter()
			.all(|item| item["id"] != second["items"][0]["id"])
	);
	let keys: Vec<_> = items
		.iter()
		.chain(second["items"].as_array().unwrap())
		.map(|item| {
			(
				chrono::DateTime::parse_from_rfc3339(item["created_at"].as_str().unwrap()).unwrap(),
				Uuid::parse_str(item["id"].as_str().unwrap()).unwrap(),
			)
		})
		.collect();
	assert!(keys.windows(2).all(|pair| pair[0] > pair[1]));
	let other = crate::endpoint::tenant_token(&execution.app.runtime.store, "globex").await;
	let response = http_client
		.get(format!("{}/api/human-requests", execution.app.server.url))
		.bearer_auth(other)
		.send()
		.await
		.unwrap();
	let status = response.status();
	let body = response.text().await.unwrap();
	assert_eq!(status, 200, "{body}");
	for item in items.iter().chain(second["items"].as_array().unwrap()) {
		assert!(
			!body.contains(item["id"].as_str().unwrap()),
			"{status}: {body}"
		);
	}
}

#[rstest]
#[tokio::test]
async fn human_requests_hidden_by_current_human_read_policy_are_not_listed(
	#[future] execution: ExecutionFixture,
) {
	let execution = Box::pin(execution).await;
	let run = claim(&execution).await;
	execution
		.app
		.runtime
		.store
		.human_request(&TEST_FIXTURE, &run, "QUESTION", "Private", "human-policy")
		.await
		.unwrap();
	let mut policy = execution.policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-human-read","effect":"deny","subjects":{"any":true},"actions":["human.read"],"resources":{"kinds":["*"]}}));
	assert_json(
		execution
			.app
			.deployment_administrator
			.post(
				"/api/authorization/acme",
				&json!({"expected_revision":1,"bundle":policy}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let page = assert_json(
		execution.subject.get("/api/human-requests").await.unwrap(),
		200,
	);
	assert!(page["items"].as_array().unwrap().is_empty());
	assert_json(
		execution
			.subject
			.get(&format!("/api/human-requests?run={}", run.id))
			.await
			.unwrap(),
		403,
	);
}

#[rstest]
#[tokio::test]
async fn human_request_list_filters_answered_and_reports_waiting_deadline(
	#[future] execution: ExecutionFixture,
) {
	use aidash_server::domain::{ReadyState, ResumeState, RunState, WaitingState};
	use reinhardt::db::orm::Json as DbJson;
	let execution = Box::pin(execution).await;
	let run = claim(&execution).await;
	let request = execution
		.app
		.runtime
		.store
		.human_request(
			&TEST_FIXTURE,
			&run,
			"QUESTION",
			"Question",
			"deadline-question",
		)
		.await
		.unwrap();
	let deadline = chrono::Utc::now() + chrono::Duration::hours(1);
	let state = RunState::Waiting(Box::new(WaitingState::Human {
		request_id: request.id,
		answer_by: Some(deadline),
		resume: ResumeState::Ready(ReadyState {}),
	}));
	execution.app.database.fixture(async |tx| {
		let row = aidash_server::apps::execution::models::Run::objects()
			.filter(aidash_server::apps::execution::models::Run::field_id().eq(run.id))
			.get_with_db(tx).await?;
		let pending = DbJson(json!({"state_version": 1, "data": json!(state)["data"], "recovery": {"retry": null, "lease_recovered": false}}));
		aidash_server::database::lock_order::execute_update_for_mode(
			tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(row.id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("phase", "WAITING")
					.value("pending", pending.0)
					.and_where(
						reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(row.id)),
					);
			},
		)
		.await?;
		Ok(())
	}).await;
	let path = format!("/api/human-requests?run={}", run.id);
	let pending = assert_json(execution.subject.get(&path).await.unwrap(), 200);
	let actual =
		chrono::DateTime::parse_from_rfc3339(pending["items"][0]["answer_by"].as_str().unwrap())
			.unwrap();
	assert_eq!(actual, deadline);
	execution
		.app
		.database
		.fixture(async |tx| {
			let mut row = HumanRequest::objects()
				.filter(HumanRequest::field_id().eq(request.id))
				.get_with_db(tx)
				.await?;
			row.response = Some(DbJson(json!({"answer": "there"})));
			row.answered_by = Some("alice".to_owned());
			HumanRequest::objects().update_with_conn(tx, &row).await?;
			Ok(())
		})
		.await;
	let pending = assert_json(execution.subject.get(&path).await.unwrap(), 200);
	assert!(pending["items"].as_array().unwrap().is_empty());
	let answered = assert_json(
		execution
			.subject
			.get(&format!("{path}&state=answered"))
			.await
			.unwrap(),
		200,
	);
	assert_eq!(answered["items"][0]["id"], request.id.to_string());
	assert!(answered["items"][0].get("answer_by").is_none());
	let all = assert_json(
		execution
			.subject
			.get(&format!("{path}&state=all"))
			.await
			.unwrap(),
		200,
	);
	assert_eq!(all["items"].as_array().unwrap().len(), 1);
}

#[rstest]
#[tokio::test]
async fn control_rotates_credentials_atomically_and_cancellation_remains_terminal(
	#[future] execution: ExecutionFixture,
) {
	// Arrange an admitted scoped execution without starting inference.
	let execution = Box::pin(execution).await;
	let app = &execution.app;
	let run = claim(&execution).await;
	let url = format!("/api/executions/{}/control", run.id);
	assert_json_rejection(
		execution
			.subject
			.post(&url, &json!({"action":"invalid"}), "json")
			.await
			.unwrap(),
		422,
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| app
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.revision,
		run.revision
	);
	let paused = assert_json(
		execution
			.subject
			.post(&url, &json!({"action":"pause"}), "json")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(paused["control"], "PAUSED");

	// A fresh credential becomes the durable grant only with successful resume.
	let mut accepted = Uuid::nil();
	for (action, status) in [("resume", 200), ("resume", 409)] {
		let credential =
			crate::endpoint::issued_credential(&app.runtime.store, "acme", "alice").await;
		execution
			.subject
			.set_header(
				"Authorization",
				&format!("Bearer {}", credential["token"].as_str().unwrap()),
			)
			.await
			.unwrap();
		let result = assert_json(
			execution
				.subject
				.post(&url, &json!({"action": action}), "json")
				.await
				.unwrap(),
			status,
		);
		if status == 200 {
			assert_eq!(result["control"], "ACTIVE");
			accepted = Uuid::parse_str(credential["credential"]["id"].as_str().unwrap()).unwrap();
		}
		let grant = app
			.database
			.fixture(async |tx| {
				Ok(AuthorizationExecution::objects()
					.filter(AuthorizationExecution::field_run_id().eq(run.id))
					.get_with_db(tx)
					.await?)
			})
			.await;
		assert_eq!(
			grant.credential_id(),
			accepted,
			"failed resume must roll back credential rotation"
		);
		if status == 200 {
			let cancelled = assert_json(
				execution
					.subject
					.post(&url, &json!({"action":"cancel"}), "json")
					.await
					.unwrap(),
				200,
			);
			assert_eq!(cancelled["control"], "CANCELLED");
		}
	}
	let events = test_root(async |outside| {
		app.runtime
			.store
			.events(outside, &TEST_FIXTURE, 0, Some(run.thread_id), 500)
			.await
	})
	.await
	.unwrap();
	let actions: Vec<_> = events
		.iter()
		.filter(|event| event.kind == "execution.control")
		.map(|event| event.data["action"].as_str().unwrap())
		.collect();
	assert_eq!(actions, ["pause", "resume", "cancel"]);
	let harness = Harness {
		federation: app.runtime.clone(),
	};
	assert!(harness.worker_once().await.unwrap());
	assert_eq!(
		aidash_server::database::test_root(async |outside| app
			.runtime
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"CANCELLED"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| app
			.runtime
			.store
			.task(outside, &TEST_FIXTURE, run.task_id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_server::domain::TaskStatus::Cancelled
	);
}

#[rstest]
#[tokio::test]
async fn a_worker_leaves_future_run_state_intact_until_the_person_cancels(
	#[future] execution: ExecutionFixture,
) {
	use aidash_server::apps::execution::models::Run as RunRow;

	let execution = Box::pin(execution).await;
	let run = claim(&execution).await;
	let app = &execution.app;
	let future_pending = app
		.database
		.fixture(async |tx| {
			let mut row = RunRow::objects()
				.filter(RunRow::field_id().eq(run.id))
				.get_with_db(tx)
				.await?;
			row.pending.0["state_version"] = json!(2);
			RunRow::objects().update_with_conn(tx, &row).await?;
			Ok(row.pending.0)
		})
		.await;

	let harness = Harness {
		federation: app.runtime.clone(),
	};
	assert!(!harness.worker_once().await.unwrap());
	let path = format!("/api/executions/{}", run.id);
	let detail = assert_json(execution.subject.get(&path).await.unwrap(), 200);
	assert_eq!(detail["run"]["control"], "ACTIVE");
	assert_eq!(detail["run"]["phase"], "READY");
	assert!(detail["run"]["state"].is_null(), "{detail}");
	assert_eq!(detail["media_input_routes"], json!([]));
	assert!(
		detail["run"]["state_error"]
			.as_str()
			.unwrap()
			.contains("run state version 2"),
		"{detail}"
	);
	let still_pending = app
		.database
		.fixture(async |tx| {
			let row = RunRow::objects()
				.filter(RunRow::field_id().eq(run.id))
				.get_with_db(tx)
				.await?;
			assert_eq!(row.revision, run.revision);
			assert_eq!(row.lease_owner, run.lease_owner);
			Ok(row.pending.0)
		})
		.await;
	assert_eq!(still_pending, future_pending);

	let cancelled = assert_json(
		execution
			.subject
			.post(
				&format!("{path}/control"),
				&json!({"action":"cancel"}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(cancelled["control"], "CANCELLED");
	for _ in 0..4 {
		harness.worker_once().await.unwrap();
		// Cancelling an unloadable Run records a Failure Delivery, which makes
		// the state readable again.
		let saved = aidash_server::database::test_root(async |outside| {
			execution
				.app
				.runtime
				.store
				.run(outside, &TEST_FIXTURE, run.id)
				.await
		})
		.await;
		if saved.is_ok_and(|saved| saved.phase().as_str() == "CANCELLED") {
			break;
		}
	}
	let saved = aidash_server::database::test_root(async |outside| {
		app.runtime.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(saved.phase().as_str(), "CANCELLED");
	assert_eq!(saved.step, run.step);
	assert_eq!(
		aidash_server::database::test_root(async |outside| app
			.runtime
			.store
			.task(outside, &TEST_FIXTURE, run.task_id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_server::domain::TaskStatus::Cancelled
	);
}

#[rstest]
#[tokio::test]
async fn human_answers_replay_once_and_enforce_live_read_and_write_authority(
	#[from(crate::endpoint::endpoint)] _endpoint: crate::endpoint::EndpointFuture,
	#[future]
	#[with("aidash://endpoint-test", _endpoint.clone())]
	execution: ExecutionFixture,
	#[from(crate::endpoint::anonymous_client)]
	#[with(_endpoint.clone())]
	_credential_client_0: crate::endpoint::ClientFuture,
) {
	// Arrange a durable human request in a scoped execution.
	let execution = Box::pin(execution).await;
	let app = &execution.app;
	let run = claim(&execution).await;
	let request = app
		.runtime
		.store
		.human_request(
			&TEST_FIXTURE,
			&run,
			"QUESTION",
			"Which destination?",
			"endpoint-question",
		)
		.await
		.unwrap();
	let replay = app
		.runtime
		.store
		.human_request(
			&TEST_FIXTURE,
			&run,
			"QUESTION",
			"Which destination?",
			"endpoint-question",
		)
		.await
		.unwrap();
	assert_eq!(replay.id, request.id);
	assert!(
		app.runtime
			.store
			.human_request(
				&TEST_FIXTURE,
				&run,
				"QUESTION",
				"Changed question",
				"endpoint-question"
			)
			.await
			.is_err()
	);
	let url = format!("/api/human-requests/{}/answer", request.id);
	let foreign = subject(app, "outsider", _credential_client_0.await).await;
	assert_json(
		foreign
			.post(&url, &json!({"destination":"private"}), "json")
			.await
			.unwrap(),
		403,
	);
	assert_json(
		execution
			.subject
			.post(&url, &json!(null), "json")
			.await
			.unwrap(),
		400,
	);

	// Concurrent retries store one answer and one corresponding event.
	let response = json!({"destination":"selected"});
	let (first, replay) = tokio::join!(
		execution.subject.post(&url, &response, "json"),
		execution.subject.post(&url, &response, "json"),
	);
	let first = assert_json(first.unwrap(), 200);
	assert_eq!(assert_json(replay.unwrap(), 200), first);
	assert_eq!(first["response"], response);
	assert_eq!(first["answered_by"], "alice");
	assert_json(
		execution
			.subject
			.post(&url, &json!({"destination":"changed"}), "json")
			.await
			.unwrap(),
		409,
	);
	let events = test_root(async |outside| {
		app.runtime
			.store
			.events(outside, &TEST_FIXTURE, 0, Some(run.thread_id), 500)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		events
			.iter()
			.filter(|event| event.kind == "human.requested")
			.count(),
		1
	);
	assert_eq!(
		events
			.iter()
			.filter(|event| event.kind == "human.answered")
			.count(),
		1
	);

	// A new policy denial blocks the next answer without changing saved state.
	let pending = app
		.runtime
		.store
		.human_request(
			&TEST_FIXTURE,
			&run,
			"QUESTION",
			"Still allowed?",
			"denied-question",
		)
		.await
		.unwrap();
	let mut policy = execution.policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-answers","effect":"deny","subjects":{"any":true},"actions":["human.answer"],"resources":{"kinds":["*"]}}));
	assert_json(
		app.deployment_administrator
			.post(
				"/api/authorization/acme",
				&json!({"expected_revision":1,"bundle":policy}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_json(
		execution
			.subject
			.post(
				&format!("/api/human-requests/{}/answer", pending.id),
				&json!("denied"),
				"json",
			)
			.await
			.unwrap(),
		403,
	);
	let persisted = HumanRequest::objects()
		.filter(HumanRequest::field_id().eq(pending.id))
		.get_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert!(persisted.response.is_none());
	assert!(persisted.answered_by.is_none());
}

#[rstest]
#[tokio::test]
async fn setting_request_writes_only_to_the_named_secret_and_records_the_receipt(
	#[future] execution: ExecutionFixture,
) {
	use secrecy::ExposeSecret;
	let mut execution = Box::pin(execution).await;
	let app = &mut execution.app;
	let dir = tempfile::tempdir().unwrap();
	let master = dir.path().join("master");
	let fingerprint = dir.path().join("fingerprint");
	std::fs::write(&master, "66".repeat(32)).unwrap();
	std::fs::write(&fingerprint, "setting-request-fixture-fingerprint-key").unwrap();
	let settings=serde_json::from_value(json!({"fingerprint_key":{"file":fingerprint},"store":{"kind":"postgres","master_key":{"file":master}}})).unwrap();
	test_root(async |outside| {
		aidash_server::bootstrap::configure_provider_credentials(
			outside,
			&mut app.runtime.store,
			&settings,
		)
		.await
	})
	.await
	.unwrap();
	aidash_server::bootstrap::configure_tenant_secrets(
		&mut app.runtime.store,
		&settings,
		aidash_server::bootstrap::ProcessRole::Server,
	)
	.unwrap();
	app.context.set_singleton(app.runtime.clone());
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	// Seed a deployment-owned Agent in the disposable Tenant; the public Registry
	// correctly rejects owner registrations under the aidash prefix.
	let mut agent = aidash_server::database::test_root(async |outside| {
		app.runtime
			.registry
			.get(outside, &tenant, "research", "1.0.0")
			.await
	})
	.await
	.unwrap();
	agent.id = "aidash.tenant-configurator".into();
	agent.version = "1.0.0-setting-fixture".into();
	sqlx::query(
		"INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme',$1,$2,'agent',$3)",
	)
	.bind(&agent.id)
	.bind(&agent.version)
	.bind(json!(agent))
	.execute(app.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	let task = aidash_server::database::test_root(async |outside| {
		app.runtime
			.store
			.task(outside, &TEST_FIXTURE, execution.task)
			.await
	})
	.await
	.unwrap();
	// Only a Tenant Administrator's dashboard session admits the Tenant
	// Configurator (ADR 0151), so the fixture queues its Run directly.
	crate::endpoint::approve_agent(&app.runtime, "acme", &agent).await;
	let run = crate::endpoint::local_run(
		&app.runtime.store,
		&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
		&task,
		&agent,
	)
	.await;
	let prompt =
		json!({"kind":"secret","name":"fixture-key","label":"API key","hosts":["api.example.com"]});
	let request = app
		.runtime
		.store
		.human_request(
			&TEST_FIXTURE,
			&run,
			aidash_domain::setting_requests::KIND,
			&prompt.to_string(),
			"setting-fixture",
		)
		.await
		.unwrap();
	let url = format!("/api/setting-requests/{}/answer", request.id);
	let rejected = assert_json(
		execution
			.subject
			.post(
				&url,
				&json!({"action":"accept","value":"invalid\nsecret","language":"ja"}),
				"json",
			)
			.await
			.unwrap(),
		400,
	);
	assert!(rejected.to_string().contains("改行"));
	assert!(!rejected.to_string().contains("invalid"));
	let forged = format!("/api/human-requests/{}/answer", request.id);
	assert_json(
		execution
			.subject
			.post(
				&forged,
				&json!({"name":"fixture-key","outcome":"saved"}),
				"json",
			)
			.await
			.unwrap(),
		400,
	);

	let value = "secret-value-for-the-setting-form".repeat(200);
	let payload = json!({"action":"accept","value":value});
	let service = app.runtime.store.tenant_secrets.as_ref().unwrap();
	let saved = assert_json(
		execution
			.subject
			.post(&url, &payload, "json")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(
		saved["response"],
		json!({"name":"fixture-key","outcome":"saved"})
	);
	assert_eq!(saved["answered_by"], "alice");
	assert!(!saved.to_string().contains(&value));
	assert_eq!(
		service
			.resolve_value("acme", "fixture-key", "https://api.example.com/tool")
			.await
			.unwrap()
			.expose_secret(),
		value.as_str()
	);
	assert!(
		service
			.resolve_value("acme", "fixture-key", "https://other.example.com/tool")
			.await
			.is_err()
	);
	let metadata = service
		.get_owned("acme", None, "fixture-key")
		.await
		.unwrap();
	assert_json(
		execution
			.subject
			.post(&url, &payload, "json")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(
		service
			.get_owned("acme", None, "fixture-key")
			.await
			.unwrap()
			.revision,
		metadata.revision
	);

	let later = app
		.runtime
		.store
		.human_request(
			&TEST_FIXTURE,
			&run,
			aidash_domain::setting_requests::KIND,
			&prompt.to_string(),
			"declined-setting-fixture",
		)
		.await
		.unwrap();
	let declined = assert_json(
		execution
			.subject
			.post(
				&format!("/api/setting-requests/{}/answer", later.id),
				&json!({"action":"decline"}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(
		declined["response"],
		json!({"name":"fixture-key","outcome":"declined"})
	);
	// Simulate a writer that passed authorization just before the decline committed.
	// It must never replace the pinned value or publish an additional saved receipt.
	assert!(
		test_root(async |outside| service
			.put_setting(
				outside,
				later.id,
				"acme",
				"fixture-key",
				vec!["api.example.com".into()],
				String::from("superseded answer").into(),
				"alice",
			)
			.await)
		.await
		.is_err()
	);
	assert_eq!(
		service
			.resolve_value("acme", "fixture-key", "https://api.example.com/tool")
			.await
			.unwrap()
			.expose_secret(),
		value.as_str()
	);
	assert_eq!(
		service
			.get_owned("acme", None, "fixture-key")
			.await
			.unwrap()
			.revision,
		metadata.revision
	);
}

#[rstest]
#[case::approve("pending", "approve", "approved")]
#[case::revise("pending", "request_changes", "changes_requested")]
#[case::merge_conflict("conflict", "request_changes", "changes_requested")]
#[case::verification_failure("verification_failed", "request_changes", "changes_requested")]
#[tokio::test]
async fn only_a_person_decides_a_parked_completion_and_queues_one_wake(
	#[future] execution: ExecutionFixture,
	#[case] initial: &str,
	#[case] action: &str,
	#[case] status: &str,
) {
	use aidash_domain::{ReadyState, ResumeState, RunState, WaitingState};
	use aidash_server::apps::execution::{
		activation::models::RunActivations,
		models::{CompletionReviewRecord as Review, Run as RunRow, states::RunPhase},
	};
	let execution = Box::pin(execution).await;
	let run = claim(&execution).await;
	let app = &execution.app;
	let thread = aidash_server::database::test_root(async |outside| {
		app.runtime
			.store
			.thread(outside, &TEST_FIXTURE, run.thread_id)
			.await
	})
	.await
	.unwrap();
	let id = Uuid::new_v4();
	let now = chrono::Utc::now();
	let review = Review {
		id,
		tenant: "acme".into(),
		node: thread.node.to_string(),
		thread_id: thread.id,
		root_task_id: run.task_id,
		run_id: run.id,
		scratch_space_id: thread.scratch_space_id,
		status: initial.into(),
		thread_revision: thread.revision,
		verified_space_base_version_id: None,
		prior_space_base_version_id: None,
		candidate_digest: None,
		completion_key: run.completion_key(),
		outcome_snapshot: None,
		detail: None,
		decided_by: None,
		decided_at: None,
		created_at: now,
		updated_at: now,
	};
	let mut tx = app.database.begin_fixture().await;
	Review::objects()
		.insert_with_executor(tx.as_mut(), &review)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	app.database
		.fixture(async |tx| {
			let mut row = RunRow::objects()
				.filter(RunRow::field_id().eq(run.id))
				.get_with_db(tx)
				.await?;
			row.phase = RunPhase::Waiting;
			row.pending = aidash_domain::run_state::encode(
				&RunState::Waiting(Box::new(WaitingState::CompletionReview {
					review_id: id,
					resume: ResumeState::Ready(ReadyState {}),
				})),
				&run.recovery,
			)
			.unwrap()
			.into();
			RunRow::objects().update_with_conn(tx, &row).await?;
			let parked = RunRow::objects()
				.filter(RunRow::field_id().eq(run.id))
				.get_with_db(tx)
				.await?;
			assert_eq!(parked.wake_kind, "event_only");
			assert_eq!(parked.next_wake_at, None);
			Ok(())
		})
		.await;
	let queue_url = "/api/completion-reviews";
	let queue = assert_json(execution.subject.get(queue_url).await.unwrap(), 200);
	assert_eq!(queue.as_array().unwrap().len(), 1);
	assert_eq!(queue[0]["review_id"], json!(id));
	let summary = &queue[0]["outcome_summary"];
	assert_eq!(summary["root_task_id"], json!(run.task_id));
	assert_eq!(summary["completion_review"]["status"], initial);
	assert_eq!(
		summary["completion_review"]["thread_revision"],
		thread.revision
	);
	let url = format!("/api/completion-reviews/{id}/decide");
	let mut decision = json!({"action":action,"expected_revision":thread.revision});
	if action == "request_changes" {
		decision["feedback"] = json!("Reconcile the table totals");
	}
	assert_json(
		app.deployment_administrator
			.post(&url, &decision, "json")
			.await
			.unwrap(),
		403,
	);
	// The fixture grants all actions to the Agent as well as to Alice.
	// Even a host-issued Agent credential cannot answer for her.
	let agent =
		aidash_domain::agent_subject(app.runtime.config.deployment.as_str(), "research", "1.0.0");
	let token = crate::endpoint::subject_credential(&app.runtime.store, "acme", &agent).await;
	execution
		.subject
		.set_header("Authorization", &format!("Bearer {token}"))
		.await
		.unwrap();
	assert_json(
		execution
			.subject
			.post(&url, &decision, "json")
			.await
			.unwrap(),
		403,
	);
	execution
		.subject
		.set_header(
			"Authorization",
			&format!("Bearer {}", execution.subject_token),
		)
		.await
		.unwrap();
	let stale =
		json!({"action":"request_changes","feedback":"Old","expected_revision":thread.revision+1});
	assert_json(
		execution.subject.post(&url, &stale, "json").await.unwrap(),
		409,
	);
	let empty =
		json!({"action":"request_changes","feedback":"  ","expected_revision":thread.revision});
	assert_json(
		execution.subject.post(&url, &empty, "json").await.unwrap(),
		400,
	);
	if initial != "pending" {
		let approve = json!({"action":"approve","expected_revision":thread.revision});
		assert_json(
			execution
				.subject
				.post(&url, &approve, "json")
				.await
				.unwrap(),
			409,
		);
	}
	let result = assert_json(
		execution
			.subject
			.post(&url, &decision, "json")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(
		assert_json(execution.subject.get(queue_url).await.unwrap(), 200),
		json!([])
	);
	assert_eq!(result["status"], status);
	assert_eq!(result["decided_by"], "alice");
	assert_eq!(result["detail"], decision["feedback"]);
	assert_json(
		execution
			.subject
			.post(&url, &decision, "json")
			.await
			.unwrap(),
		409,
	);
	let mut tx = app.database.begin_fixture().await;
	let wakes = RunActivations::objects()
		.filter(RunActivations::field_run_id().eq(run.id))
		.filter(RunActivations::field_reason().eq("completion_review"))
		.all_with_executor(tx.as_mut())
		.await
		.unwrap();
	assert_eq!(wakes.len(), 1);
	assert_eq!(wakes[0].state, "pending");
	tx.commit().await.unwrap();
}
