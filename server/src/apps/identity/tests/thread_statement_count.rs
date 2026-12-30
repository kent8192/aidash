#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
//! The Thread detail read does not add SQL round trips for each row it returns (#1294).
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
#[allow(unused_imports)]
use aidash_server_test_support::statements;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

const CEILING: usize = 100;

/// Add Tasks, Messages and Events until the Thread holds the given totals.
/// Returns the ids of every Message added.
#[allow(clippy::too_many_arguments)]
async fn grow(
	app: &common::TestApplication,
	token: &str,
	db: &sqlx::PgPool,
	thread: Uuid,
	root: Uuid,
	tasks: usize,
	messages: usize,
	events: usize,
) -> (Vec<Uuid>, Vec<Uuid>) {
	let have: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks WHERE thread_id = $1")
		.bind(thread)
		.fetch_one(db)
		.await
		.unwrap();
	let mut task_ids = Vec::new();
	for _ in (have as usize)..tasks {
		let (status, task) = common::request(
			app,
			token,
			"POST",
			&format!("/api/threads/{thread}/tasks"),
			json!({"title":"Measured task","description":"Read me","parent_id":root}),
		)
		.await;
		assert_eq!(status, 200, "{task}");
		task_ids.push(task["id"].as_str().unwrap().parse().unwrap());
	}
	let have: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE thread_id = $1")
		.bind(thread)
		.fetch_one(db)
		.await
		.unwrap();
	let mut message_ids = Vec::new();
	for _ in (have as usize)..messages {
		let id = Uuid::new_v4();
		sqlx::query("INSERT INTO messages (id, tenant, thread_id, sender, content, idempotency_key) VALUES ($1, 'acme', $2, 'alice', 'Measured', $1::text)")
			.bind(id).bind(thread).execute(db).await.unwrap();
		message_ids.push(id);
	}
	let node: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
		.bind(thread)
		.fetch_one(db)
		.await
		.unwrap();
	let have: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE thread_id = $1")
		.bind(thread)
		.fetch_one(db)
		.await
		.unwrap();
	for _ in (have as usize)..events {
		sqlx::query("INSERT INTO events (id, tenant, node, thread_id, kind, data) VALUES ($1, 'acme', $2, $3, 'fixture.measured', '{}')")
			.bind(Uuid::new_v4()).bind(&node).bind(thread).execute(db).await.unwrap();
	}
	(task_ids, message_ids)
}

/// One measured `GET /api/threads/{id}` after a warm-up read.
async fn measured_read(
	app: &common::TestApplication,
	token: &str,
	thread: Uuid,
	label: &str,
) -> (Value, usize) {
	let path = format!("/api/threads/{thread}");
	let (status, body) = common::request(app, token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{body}");
	let ((status, body), recorded) =
		statements::recorded(common::request(app, token, "GET", &path, Value::Null)).await;
	assert_eq!(status, 200, "{body}");
	assert!(
		!recorded.is_empty(),
		"the recorder must observe the Thread read"
	);
	eprintln!("THREAD_STATEMENTS {label} count={}", recorded.len());
	let mut by_type = BTreeMap::new();
	for statement in &recorded {
		let summary = statement.split("\" \"").next().unwrap_or(statement);
		*by_type.entry(summary).or_insert(0_usize) += 1;
	}
	for (summary, count) in by_type {
		eprintln!("THREAD_STATEMENT_TYPE {label} {count} {summary}");
	}
	(body, recorded.len())
}

// The SQL recorder follows the request future. Dispatch through the
// production router directly so its queries run under that subscriber.
#[rstest::rstest]
#[tokio::test]
async fn thread_read_statement_count_does_not_grow_with_rows(
	#[future(awt)]
	#[from(common::direct_application)]
	#[with(aidash_server::http::Settings { actor_burst: 100_000, ..Default::default() })]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, root) =
		common::bootstrap_unassigned(&f, &app, "http://127.0.0.1:9", false, false).await;
	let db = f.store.pool.fixture_driver();
	let thread: Uuid = sqlx::query_scalar("SELECT thread_id FROM tasks WHERE id = $1")
		.bind(root)
		.fetch_one(db)
		.await
		.unwrap();
	grow(&app, &token, db, thread, root, 2, 2, 14).await;
	let (few_body, few) = measured_read(&app, &token, thread, "few").await;
	grow(&app, &token, db, thread, root, 10, 10, 70).await;
	let (many_body, many) = measured_read(&app, &token, thread, "many").await;
	assert_eq!(
		many_body["tasks"].as_array().unwrap().len(),
		10,
		"{many_body}"
	);
	assert_eq!(
		many_body["messages"].as_array().unwrap().len(),
		10,
		"{many_body}"
	);
	eprintln!(
		"THREAD_ROWS few: tasks={} messages={} events={}; many: events={}",
		few_body["tasks"].as_array().unwrap().len(),
		few_body["messages"].as_array().unwrap().len(),
		few_body["events"].as_array().unwrap().len(),
		many_body["events"].as_array().unwrap().len(),
	);
	assert_eq!(few, many, "few={few}, many={many}");
	assert!(many <= CEILING, "{many} statements");
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn thread_read_denied_task_and_message_stay_hidden(
	#[future(awt)]
	#[from(common::direct_application)]
	#[with(aidash_server::http::Settings { actor_burst: 100_000, ..Default::default() })]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut bundle, token, root) =
		common::bootstrap_unassigned(&f, &app, "http://127.0.0.1:9", false, false).await;
	let db = f.store.pool.fixture_driver();
	let thread: Uuid = sqlx::query_scalar("SELECT thread_id FROM tasks WHERE id = $1")
		.bind(root)
		.fetch_one(db)
		.await
		.unwrap();
	let (tasks, messages) = grow(&app, &token, db, thread, root, 2, 2, 14).await;
	let (denied_task, denied_message) = (tasks[0], messages[0]);
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-task", "effect":"deny", "subjects":{"ids":["alice"]},
		"actions":["task.read"], "resources":{"kinds":["task"],"ids":[denied_task]}
	}));
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-message", "effect":"deny", "subjects":{"ids":["alice"]},
		"actions":["message.read"], "resources":{"kinds":["message"],"ids":[denied_message]}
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
	let mut counts = Vec::new();
	for (want_tasks, want_messages, events) in [(2, 2, 14), (10, 10, 70)] {
		let (more_tasks, more_messages) = grow(
			&app,
			&token,
			db,
			thread,
			root,
			want_tasks,
			want_messages,
			events,
		)
		.await;
		let _ = (more_tasks, more_messages);
		let (body, count) = measured_read(&app, &token, thread, "denied").await;
		let shown = body.to_string();
		assert!(!shown.contains(&denied_task.to_string()), "{body}");
		assert!(!shown.contains(&denied_message.to_string()), "{body}");
		assert_eq!(
			body["tasks"].as_array().unwrap().len(),
			want_tasks - 1,
			"{body}"
		);
		assert_eq!(
			body["messages"].as_array().unwrap().len(),
			want_messages - 1,
			"{body}"
		);
		counts.push(count);
	}
	assert_eq!(counts[0], counts[1], "{counts:?}");
	assert!(counts[1] <= CEILING, "{counts:?}");
	common::cleanup(f, &url, &schema).await;
}
