#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
//! The dashboard read does not add SQL round trips for each Run in its window.
use aidash_server::database::fixture::PoolFixture as _;
use serde_json::{Value, json};
#[path = "../../execution/tests/support/fixtures.rs"]
mod common;
#[path = "../../execution/tests/support/statements.rs"]
mod statements;

// The SQL recorder follows the request future. Dispatch through the
// production router directly so its queries run under that subscriber.
#[rstest::rstest]
#[tokio::test]
async fn state_statement_count_does_not_grow_with_runs(
	#[future(awt)]
	#[from(common::direct_application)]
	#[with(aidash_server::http::Settings { actor_burst: 100_000, ..Default::default() })]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, first_task) =
		common::bootstrap_unassigned(&f, &app, "http://127.0.0.1:9", false, false).await;
	let mut few = 0;
	for index in 0..30 {
		let task = if index == 0 {
			first_task.to_string()
		} else {
			let (status, thread) = common::request(
				&app,
				&token,
				"POST",
				"/api/threads",
				json!({"title":"Measured","request":"Create a run","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
			)
			.await;
			assert_eq!(status, 200, "{thread}");
			thread["task"]["id"].as_str().unwrap().to_owned()
		};
		let (status, run) = common::request(
			&app,
			&token,
			"POST",
			&format!("/api/tasks/{task}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
		)
		.await;
		assert_eq!(status, 200, "{run}");
		if index == 2 || index == 29 {
			let (status, body) =
				common::request(&app, &token, "GET", "/api/state", Value::Null).await;
			assert_eq!(status, 200, "{body}");
			let ((status, body), statements) = statements::recorded(common::request(
				&app,
				&token,
				"GET",
				"/api/state",
				Value::Null,
			))
			.await;
			assert_eq!(status, 200, "{body}");
			assert!(
				!statements.is_empty(),
				"the recorder must observe the state read"
			);
			assert!(statements.len() <= 100, "{} statements", statements.len());
			assert_eq!(body["runs"].as_array().unwrap().len(), index + 1);
			println!(
				"STATE_STATEMENTS runs={} count={}",
				index + 1,
				statements.len()
			);
			if index == 2 {
				assert!(body["next_cursors"]["events"].is_null());
				few = statements.len();
			} else {
				// The extra row used for lookahead must stay on the next page.
				let events = body["events"].as_array().unwrap();
				assert_eq!(
					events.len(),
					aidash_application::authorization::projection::EVENT_PROJECTION_PAGE
				);
				let cursor = body["next_cursors"]["events"].as_str().unwrap();
				assert_eq!(cursor, events[0]["sequence"].to_string());
				let (status, older) =
					common::get(&app, &token, &format!("/api/state?events_before={cursor}")).await;
				assert_eq!(status, 200, "{older}");
				let previous = older["events"].as_array().unwrap().last().unwrap();
				assert!(
					previous["sequence"].as_i64().unwrap()
						< events[0]["sequence"].as_i64().unwrap()
				);
				assert!(older["next_cursors"]["events"].is_null());
				assert_eq!(
					few,
					statements.len(),
					"few={few}, many={}",
					statements.len()
				);
			}
		}
	}
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn state_statement_count_is_bounded_with_denied_provenance_and_human_request(
	#[future(awt)]
	#[from(common::direct_application)]
	#[with(aidash_server::http::Settings { actor_burst: 100_000, ..Default::default() })]
	fixture: common::ApplicationFixture,
) {
	use uuid::Uuid;

	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut bundle, token, first_task) =
		common::bootstrap_unassigned(&f, &app, "http://127.0.0.1:9", false, false).await;
	let db = f.store.pool.fixture_driver();
	let thread: Uuid = sqlx::query_scalar("SELECT thread_id FROM tasks WHERE id = $1")
		.bind(first_task)
		.fetch_one(db)
		.await
		.unwrap();
	let messages = [Uuid::new_v4(), Uuid::new_v4()];
	for id in messages {
		sqlx::query("INSERT INTO messages (id, tenant, thread_id, sender, content, idempotency_key) VALUES ($1, 'acme', $2, 'alice', 'Source', $1::text)")
			.bind(id).bind(thread).execute(db).await.unwrap();
	}
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-source", "effect":"deny", "subjects":{"ids":["alice"]},
		"actions":["message.read"], "resources":{"kinds":["message"],"ids":[messages[1]]}
	}));
	let (status, body) = common::request(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":bundle}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let mut few = 0;
	let mut hidden = Vec::new();
	let mut visible = Vec::new();
	for index in 0..30 {
		let task = if index == 0 {
			first_task
		} else {
			let (status, task) = common::request(
				&app,
				&token,
				"POST",
				&format!("/api/threads/{thread}/tasks"),
				json!({"title":"Measured task","description":"Create a run","parent_id":first_task}),
			)
			.await;
			assert_eq!(status, 200, "{task}");
			task["id"].as_str().unwrap().parse().unwrap()
		};
		let (status, body) = common::request(
			&app,
			&token,
			"POST",
			&format!("/api/tasks/{task}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		let run: Uuid = sqlx::query_scalar("SELECT id FROM task_executions WHERE task_id = $1")
			.bind(task)
			.fetch_one(db)
			.await
			.unwrap();
		let is_hidden = index % 2 == 1;
		if is_hidden {
			hidden.push(run);
		} else {
			visible.push(run);
		}
		sqlx::query("INSERT INTO authorization_run_reads (run_id, tenant, thread_id, resource_kind, resource_id) VALUES ($1, 'acme', $2, 'message', $3)")
			.bind(run).bind(thread).bind(messages[usize::from(is_hidden)]).execute(db).await.unwrap();
		// A Run reads only what reached it (ADR 0221). The hidden Runs received
		// the policy-denied message, so policy alone hides them.
		sqlx::query("INSERT INTO authorization_run_inputs (run_id, tenant, thread_id, resource_kind, resource_id, walk, created_at) VALUES ($1, 'acme', $2, 'message', $3, 'producer', now())")
			.bind(run).bind(thread).bind(messages[usize::from(is_hidden)]).execute(db).await.unwrap();
		if index == 0 {
			let request = Uuid::new_v4();
			sqlx::query("INSERT INTO human_requests (id, tenant, thread_id, run_id, kind, prompt, request_key, created_at) VALUES ($1, 'acme', $2, $3, 'QUESTION', 'Still waiting?', 'measure-mixed', now())")
				.bind(request).bind(thread).bind(run).execute(db).await.unwrap();
			let state =
				aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Human {
					request_id: request,
					answer_by: None,
					resume: aidash_domain::ResumeState::Ready(aidash_domain::ReadyState {}),
				}));
			let pending = aidash_domain::run_state::encode(&state, &Default::default()).unwrap();
			let mut tx = f
				.store
				.pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
			{
				use reinhardt::query::{Alias, Expr, ExprTrait as _};
				aidash_server::database::lock_order::execute_update_for_mode(
					tx.as_mut(),
					aidash_server::database::lock_order::LockResource::TaskExecutions,
					vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
					aidash_server::database::lock_order::LockMode::Update,
					true,
					|update| {
						update
							.value(Alias::new("phase"), "WAITING")
							.value(Alias::new("pending"), pending)
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run)));
					},
				)
				.await
				.unwrap();
			}
			tx.commit().await.unwrap();
		}
		if index == 2 || index == 29 {
			let (status, body) =
				common::request(&app, &token, "GET", "/api/state", Value::Null).await;
			assert_eq!(status, 200, "{body}");
			let ((status, body), statements) = statements::recorded(common::request(
				&app,
				&token,
				"GET",
				"/api/state",
				Value::Null,
			))
			.await;
			assert_eq!(status, 200, "{body}");
			let shown = body["runs"].as_array().unwrap();
			for id in &hidden {
				assert!(
					!shown.iter().any(|row| row["id"] == id.to_string()),
					"hidden run {id}: {body}"
				);
			}
			for id in &visible {
				assert!(
					shown.iter().any(|row| row["id"] == id.to_string()),
					"visible run {id}: {body}"
				);
			}
			assert_eq!(
				body["human_requests"].as_array().unwrap().len(),
				1,
				"{body}"
			);
			if std::env::var_os("AIDASH_STATE_MEASURE_SQL").is_some() {
				for statement in &statements {
					println!("MIXED_SQL {statement}");
				}
			}
			assert!(
				!statements.is_empty(),
				"the recorder must observe the state read"
			);
			assert!(statements.len() <= 100, "{} statements", statements.len());
			println!(
				"MIXED_STATE_STATEMENTS runs={} count={}",
				index + 1,
				statements.len()
			);
			if index == 2 {
				few = statements.len();
			} else {
				assert_eq!(
					few,
					statements.len(),
					"few={few}, many={}",
					statements.len()
				);
			}
		}
	}

	// Two readers of each source share a page. Only one received the notice,
	// and only one actually wrote the policy-denied message (ADR 0221).
	// `publish` writes an output only for the recorded producer, and CI's
	// `run-input-writes` check rejects any other write to the output table, so
	// an output row without its publication cannot occur and is not set up.
	let undelivered = "DELETE FROM authorization_run_inputs WHERE run_id = $1 AND resource_id = $2";
	sqlx::query(undelivered)
		.bind(visible[1])
		.bind(messages[0])
		.execute(db)
		.await
		.unwrap();
	sqlx::query("INSERT INTO authorization_publications (resource_kind, resource_id, tenant, thread_id, producer_run_id, audience_scope, audience_id, subnode_handoff, created_at) VALUES ('message', $1, 'acme', $2, $3, 'thread', $2, false, now())")
		.bind(messages[1])
		.bind(thread)
		.bind(hidden[0])
		.execute(db)
		.await
		.unwrap();
	sqlx::query("INSERT INTO authorization_run_outputs (run_id, tenant, thread_id, resource_kind, resource_id) VALUES ($1, 'acme', $2, 'message', $3)")
		.bind(hidden[0])
		.bind(thread)
		.bind(messages[1])
		.execute(db)
		.await
		.unwrap();
	let (status, body) = common::get(&app, &token, "/api/state").await;
	assert_eq!(status, 200, "{body}");
	let shown = body["runs"].as_array().unwrap();
	let contains = |id: Uuid| shown.iter().any(|row| row["id"] == id.to_string());
	assert!(contains(visible[0]), "the recipient can read its notice");
	assert!(!contains(visible[1]), "the other Run had no Run Input");
	assert!(contains(hidden[0]), "the writer skips its own output");
	assert!(
		!contains(hidden[1]),
		"another reader of the denied message stays hidden"
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn state_statement_count_does_not_grow_with_runs_waiting_on_a_person(
	#[future(awt)]
	#[from(common::direct_application)]
	#[with(aidash_server::http::Settings { actor_burst: 100_000, ..Default::default() })]
	fixture: common::ApplicationFixture,
) {
	use uuid::Uuid;

	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, first_task) =
		common::bootstrap_unassigned(&f, &app, "http://127.0.0.1:9", false, false).await;
	let db = f.store.pool.fixture_driver();
	let thread: Uuid = sqlx::query_scalar("SELECT thread_id FROM tasks WHERE id = $1")
		.bind(first_task)
		.fetch_one(db)
		.await
		.unwrap();
	let mut few = 0;
	for index in 0..30 {
		let task = if index == 0 {
			first_task
		} else {
			let (status, task) = common::request(
				&app,
				&token,
				"POST",
				&format!("/api/threads/{thread}/tasks"),
				json!({"title":"Measured task","description":"Create a run","parent_id":first_task}),
			)
			.await;
			assert_eq!(status, 200, "{task}");
			task["id"].as_str().unwrap().parse().unwrap()
		};
		let (status, body) = common::request(
			&app,
			&token,
			"POST",
			&format!("/api/tasks/{task}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		let run: Uuid = sqlx::query_scalar("SELECT id FROM task_executions WHERE task_id = $1")
			.bind(task)
			.fetch_one(db)
			.await
			.unwrap();
		// Every Run waits on its own pending Human Request.
		let request = Uuid::new_v4();
		sqlx::query("INSERT INTO human_requests (id, tenant, thread_id, run_id, kind, prompt, request_key, created_at) VALUES ($1, 'acme', $2, $3, 'QUESTION', 'Still waiting?', $1::text, now())")
			.bind(request).bind(thread).bind(run).execute(db).await.unwrap();
		let state =
			aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Human {
				request_id: request,
				answer_by: None,
				resume: aidash_domain::ResumeState::Ready(aidash_domain::ReadyState {}),
			}));
		let pending = aidash_domain::run_state::encode(&state, &Default::default()).unwrap();
		let mut tx = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		{
			use reinhardt::query::{Alias, Expr, ExprTrait as _};
			aidash_server::database::lock_order::execute_update_for_mode(
				tx.as_mut(),
				aidash_server::database::lock_order::LockResource::TaskExecutions,
				vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
				aidash_server::database::lock_order::LockMode::Update,
				true,
				|update| {
					update
						.value(Alias::new("phase"), "WAITING")
						.value(Alias::new("pending"), pending)
						.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run)));
				},
			)
			.await
			.unwrap();
		}
		tx.commit().await.unwrap();
		if index == 2 || index == 29 {
			let (status, body) =
				common::request(&app, &token, "GET", "/api/state", Value::Null).await;
			assert_eq!(status, 200, "{body}");
			let ((status, body), statements) = statements::recorded(common::request(
				&app,
				&token,
				"GET",
				"/api/state",
				Value::Null,
			))
			.await;
			assert_eq!(status, 200, "{body}");
			assert_eq!(
				body["human_requests"].as_array().unwrap().len(),
				index + 1,
				"{body}"
			);
			assert!(
				!statements.is_empty(),
				"the recorder must observe the state read"
			);
			assert!(statements.len() <= 100, "{} statements", statements.len());
			println!(
				"WAITING_STATE_STATEMENTS requests={} count={}",
				index + 1,
				statements.len()
			);
			if index == 2 {
				few = statements.len();
			} else {
				assert_eq!(
					few,
					statements.len(),
					"few={few}, many={}",
					statements.len()
				);
			}
		}
	}
	common::cleanup(f, &url, &schema).await;
}
