#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "../../execution/tests/support/fixtures.rs"]
mod common;
use aidash_application::tenancy::TEST_FIXTURE;
use common::*;
use serde_json::{Value, json};
use uuid::Uuid;

#[rstest::rstest]
#[tokio::test]
async fn conversation_admission_is_atomic_and_records_denials_without_orphans(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let created = start_research_handoff(
		&f,
		&token,
		"Scoped conversation",
		"Complete approved work",
		"Complete approved work",
	)
	.await;
	let run = created.conductor_run;
	assert_eq!(created.root.status, aidash_domain::TaskStatus::Claimed);
	assert_eq!(
		created
			.delegation
			.as_ref()
			.map(|delegation| delegation.task_id),
		Some(created.root.id)
	);
	let chain: Vec<String> = {
		let query_bind_1 = run.id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("subject_chain")),
				))
				.from(reinhardt::query::Alias::new("authorization_execution"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(run_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	// The Conductor executes the Root Task with the requester's authority.
	assert_eq!(chain, ["alice"]);
	assert_eq!(run.agent_id, aidash_domain::tool::conductor::ID);
	assert_eq!(run.agent_version, aidash_domain::tool::conductor::VERSION);
	let sender: String = {
		let query_bind_1 = run.thread_id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("sender")),
				))
				.from(reinhardt::query::Alias::new("messages"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(thread_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(sender, "alice");
	let before:Value=sqlx::query_scalar(&reinhardt::query::Query::select().expr(reinhardt::query::Expr::cust("JSONB_BUILD_ARRAY((SELECT COUNT(*) FROM threads), (SELECT COUNT(*) FROM authorization_threads), (SELECT COUNT(*) FROM tasks), (SELECT COUNT(*) FROM conversations), (SELECT COUNT(*) FROM task_executions), (SELECT COUNT(*) FROM messages), (SELECT COUNT(*) FROM events))")).to_string(reinhardt::query::PostgresQueryBuilder)).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-execution","effect":"deny","subjects":{"any":true},"actions":["task.execute"],"resources":{"kinds":["task"]}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	assert!(
		try_start_research_handoff(
			&f,
			&token,
			"Scoped conversation",
			"Complete approved work",
			"Complete approved work",
		)
		.await
		.is_err(),
		"a refused task.execute must roll back the conducted Thread"
	);
	let after:Value=sqlx::query_scalar(&reinhardt::query::Query::select().expr(reinhardt::query::Expr::cust("JSONB_BUILD_ARRAY((SELECT COUNT(*) FROM threads), (SELECT COUNT(*) FROM authorization_threads), (SELECT COUNT(*) FROM tasks), (SELECT COUNT(*) FROM conversations), (SELECT COUNT(*) FROM task_executions), (SELECT COUNT(*) FROM messages), (SELECT COUNT(*) FROM events))")).to_string(reinhardt::query::PostgresQueryBuilder)).fetch_one(f.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(
		before, after,
		"a late admission denial must roll back the entire conversation"
	);
	let denied: i64 = sqlx::query_scalar(
		&reinhardt::query::Query::select()
			.expr(reinhardt::query::Expr::cust("COUNT(*)"))
			.from(reinhardt::query::Alias::new("authorization_decisions"))
			.and_where(reinhardt::query::Expr::cust(
				"action = 'task.execute' AND decision ->> 'reason' = 'explicit_deny'",
			))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(
		denied >= 1,
		"the refused task.execute decision must survive the rollback"
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_request_opens_a_thread_whose_root_task_carries_it(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	// Arrange
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;

	// Act: a person asks, and the host starts the conducted Thread from the
	// fixture's saved one-Agent Topology.
	let created = start_research_handoff(
		&f,
		&token,
		"Scoped conversation",
		"Complete approved work",
		"Complete approved work",
	)
	.await;

	// Assert: the Root Task carries the request, and the request is the
	// Thread's first message.
	let thread = created.thread.id;
	assert_eq!(created.thread.title, "Scoped conversation");
	assert_eq!(created.root.thread_id, thread);
	assert_eq!(created.root.description, "Complete approved work");
	assert!(created.root.parent_id.is_none());
	assert_eq!(
		created
			.delegation
			.as_ref()
			.map(|delegation| delegation.task_id),
		Some(created.root.id)
	);
	let (status, snapshot) = common::get(&app, &token, &format!("/api/threads/{thread}")).await;
	assert_eq!(status, 200, "{snapshot}");
	let tasks = snapshot["tasks"].as_array().unwrap();
	assert!(
		tasks
			.iter()
			.any(|task| task["id"] == json!(created.root.id)),
		"{snapshot}"
	);
	assert!(
		snapshot["messages"]
			.as_array()
			.unwrap()
			.iter()
			.any(|message| message["content"] == "Complete approved work"),
		"{snapshot}"
	);
	// Without a target the Thread opens empty.
	let (status, empty) = common::post(
		&app,
		&token,
		"/api/threads",
		json!({"title":"Just a Thread"}),
	)
	.await;
	assert!(
		(400..500).contains(&status),
		"a Thread without a request or a target is refused: {empty}"
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn human_interactions_enforce_tenant_actions_read_visibility_and_actor_attribution(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_server::harness::Harness;
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	// The Conductor's pinned tools leave too little room in the default
	// fixture model for all 16 concurrent messages plus the replay check.
	let model = aidash_domain::registry::EntityRef {
		id: "conversation-model".into(),
		version: "1.0.0".into(),
	};
	let (status, registered) = post(
		&app,
		&token,
		"/api/registry",
		json!({
			"id":model.id,"version":model.version,"kind":"model",
			"name":{"en":"Conversation"},"description":{"en":"Concurrent message fixture"},
			"config":{"provider":"openai_compatible","model_id":"fixture",
				"endpoint":"http://127.0.0.1:9/v1","context_window":262144,
				"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}
		}),
	)
	.await;
	assert_eq!(status, 200, "{registered}");
	let (status, approved) = post(
		&app,
		&token,
		"/api/authorization/acme/catalog/approvals",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),
			"approvals":[{"entry":model,"expected_revision":0,"enabled":true}]}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	let created = start_conducted_handoff(
		&f,
		&token,
		&aidash_domain::registry::EntityRef {
			id: "research".into(),
			version: "1.0.0".into(),
		},
		Some(aidash_server::domain::TaskModel {
			model,
			reasoning_effort: None,
		}),
		"Scoped conversation",
		"Complete approved work",
		"Complete approved work",
	)
	.await;
	let thread = created.thread.id;
	let run = created.conductor_run;
	let human = f
		.store
		.human_request(
			&TEST_FIXTURE,
			&run,
			"APPROVAL_REQUIRED",
			"private approval prompt",
			"approval-1",
		)
		.await
		.unwrap();
	let mut other = policy.clone();
	other["tenant"] = json!("other");
	common::tenant_root(&f, "other").await;
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/other",
			json!({"expected_revision":0,"bundle":other})
		)
		.await
		.0,
		200
	);
	let credential = common::issued_credential(&f.store, "other", "alice").await;
	let foreign = credential["token"].as_str().unwrap();
	for (path, body) in [
		(
			format!("/api/executions/{}/message", run.id),
			json!({"content":"foreign message"}),
		),
		(
			format!("/api/human-requests/{}/answer", human.id),
			json!({"approved":true}),
		),
		(
			format!("/api/tasks/{}/abandon", run.task_id),
			json!({"revision":1,"reason":"foreign"}),
		),
	] {
		assert_eq!(common::post(&app, foreign, &path, body).await.0, 403);
	}
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/executions/{}/message", Uuid::new_v4()),
			json!({"content":"hidden run"})
		)
		.await
		.0,
		403,
		"an inaccessible or missing run stays hidden before peer preflight"
	);
	let mut concurrent = tokio::task::JoinSet::new();
	for index in 0..16 {
		let app = app.clone();
		let token = token.clone();
		let run_id = run.id;
		concurrent.spawn(async move {
			common::post(
				&app,
				&token,
				&format!("/api/executions/{run_id}/message"),
				json!({"content":format!("parallel scoped message {index}"),"idempotency_key":Uuid::new_v4()}),
			)
			.await
		});
	}
	let responses = tokio::time::timeout(std::time::Duration::from_secs(20), async {
		let mut responses = Vec::new();
		while let Some(result) = concurrent.join_next().await {
			responses.push(result.unwrap());
		}
		responses
	})
	.await
	.expect("concurrent scoped messages must not exhaust the access pool");
	assert_eq!(responses.len(), 16);
	for (status, body) in responses {
		assert_eq!(status, 200, "{body}");
	}
	let replay_key = Uuid::new_v4();
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/executions/{}/message", run.id),
			json!({"content":"authorized message","idempotency_key":replay_key})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/executions/{}/message", run.id),
			json!({"content":"authorized message","idempotency_key":replay_key})
		)
		.await
		.0,
		200,
		"an authorized exact key replay uses the existing ledger row"
	);
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/executions/{}/message", run.id),
			json!({"content":"changed content","idempotency_key":replay_key})
		)
		.await
		.0,
		409
	);
	let sender: String = {
		let query_bind_1 = thread;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("sender")),
				))
				.from(reinhardt::query::Alias::new("messages"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(thread_id = ? AND content = 'authorized message')".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(sender, "alice");
	let (status, answer) = common::post(
		&app,
		&token,
		&format!("/api/human-requests/{}/answer", human.id),
		json!({"approved":false}),
	)
	.await;
	assert_eq!(status, 200);
	assert_eq!(answer["answered_by"], "alice");
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/human-requests/{}/answer", human.id),
			json!({"approved":false})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/human-requests/{}/answer", human.id),
			json!({"approved":true})
		)
		.await
		.0,
		409
	);
	let answered: i64 = {
		let query_bind_1 = thread;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from(reinhardt::query::Alias::new("events"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(thread_id = ? AND kind = 'human.answered')".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(answered, 1);
	let second = f
		.store
		.human_request(
			&TEST_FIXTURE,
			&run,
			"QUESTION",
			"another private prompt",
			"question-2",
		)
		.await
		.unwrap();
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-interaction","effect":"deny","subjects":{"ids":["alice"]},"actions":["human.answer","run.message","task.abandon"],"resources":{"kinds":["*"]}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/human-requests/{}/answer", second.id),
			json!({"text":"forbidden answer"})
		)
		.await
		.0,
		403
	);
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/executions/{}/message", run.id),
			json!({"content":"forbidden message"})
		)
		.await
		.0,
		403
	);
	let response: Option<Value> = {
		let query_bind_1 = second.id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("response")),
				))
				.from(reinhardt::query::Alias::new("human_requests"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert!(response.is_none());
	let count: i64 = {
		let query_bind_1 = thread;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from(reinhardt::query::Alias::new("messages"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(thread_id = ? AND content = 'forbidden message')".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(count, 0);
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-interaction-read","effect":"deny","subjects":{"any":true},"actions":["human.read","conversation.read"],"resources":{"kinds":["*"]}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":2,"bundle":policy})
		)
		.await
		.0,
		200
	);
	// A journal can contain copied human prompts. Denying the source also hides
	// that run's aggregate data instead of exposing it through its context.
	{ let query_bind_1 = run.id; let query_bind_2 = common::pending(aidash_server::domain::RunState::Waiting(Box::new(aidash_server::domain::WaitingState::Human { request_id: human.id, answer_by: None, resume: aidash_server::domain::ResumeState::Thinking(Default::default()) }))); let query_bind_3 = common::context(json!({"history":[{"seq":1,"event":{"kind":"human","request":"private approval prompt","request_kind":"APPROVAL","response":null}}],"journal":{"head":1,"imported_through":0,"inferred_through":0}})); sqlx::query(&reinhardt::query::Query::update().table(reinhardt::query::Alias::new("task_executions")).value_expr(reinhardt::query::Alias::new("phase"), reinhardt::query::Expr::cust("'WAITING'")).value_expr(reinhardt::query::Alias::new("pending"), SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![Expr::value(query_bind_2.to_owned()).into()])).value_expr(reinhardt::query::Alias::new("context"), SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![Expr::value(query_bind_3.to_owned()).into()])).and_where(SimpleExpr::CustomWithExpr("(id = ?)".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into()])).to_string(reinhardt::query::PostgresQueryBuilder)).execute(f.store.pool.fixture_driver()).await }.unwrap();
	assert_eq!(
		common::get(&app, &token, &format!("/api/executions/{}", run.id))
			.await
			.0,
		403
	);
	for path in [
		"/api/state".to_owned(),
		format!("/api/events?thread_id={thread}"),
		format!("/api/threads/{thread}"),
	] {
		let (status, value) = common::get(&app, &token, &path).await;
		assert_eq!(status, 200);
		assert!(
			!value.to_string().contains("private approval prompt"),
			"leak through {path}"
		);
		assert!(
			!value.to_string().contains("another private prompt"),
			"leak through {path}"
		);
		if path == "/api/state" {
			assert_eq!(value["conversations"], json!([]));
			assert_eq!(value["human_requests"], json!([]));
			// The Conductor's Run holds the denied prompt in its journal, so it is
			// left out. The Agent's Run carries no such evidence and stays visible.
			assert!(
				!value["runs"]
					.as_array()
					.unwrap()
					.iter()
					.any(|row| row["id"] == json!(run.id)),
				"the Conductor Run with the denied prompt leaked"
			);
		}
	}
	Harness {
		federation: f.clone(),
	}
	.worker_once()
	.await
	.unwrap();
	let paused = f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
	assert_eq!(paused.control.as_str(), "PAUSED");
	assert_eq!(paused.phase().as_str(), "WAITING");
	assert_eq!(
		json!(paused.state)["data"]["request_id"],
		human.id.to_string()
	);
	let task = f.store.task(&TEST_FIXTURE, run.task_id).await.unwrap();
	let failed = f
		.store
		.transition(
			&TEST_FIXTURE,
			task.id,
			task.revision,
			task.owner.as_deref().unwrap(),
			aidash_server::domain::TaskStatus::Failed,
		)
		.await
		.unwrap();
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/tasks/{}/abandon", task.id),
			json!({"revision":failed.revision,"reason":"stop failed child"})
		)
		.await
		.0,
		403
	);
	policy["policies"].as_array_mut().unwrap().truncate(1);
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":3,"bundle":policy})
		)
		.await
		.0,
		200
	);
	let (status, abandoned) = common::post(
		&app,
		&token,
		&format!("/api/tasks/{}/abandon", task.id),
		json!({"revision":failed.revision,"reason":"stop failed child"}),
	)
	.await;
	assert_eq!(status, 200);
	assert_eq!(abandoned["status"], "ABANDONED");
	let actor: String = {
		let query_bind_1 = thread;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("data ->> 'actor'"))
				.from(reinhardt::query::Alias::new("events"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(thread_id = ? AND kind = 'task.abandoned')".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(actor, "alice");
	cleanup(f, &url, &schema).await;
}

use reinhardt::query::QueryStatementBuilder as _;

use reinhardt::query::SimpleExpr;

use reinhardt::query::Expr;
