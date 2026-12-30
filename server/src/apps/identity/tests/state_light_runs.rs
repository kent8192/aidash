#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
//! Run lists expose aggregates, while the detail endpoint retains context.
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use serde_json::{Value, json};
use uuid::Uuid;

#[rstest::rstest]
#[tokio::test]
async fn all_run_lists_are_light_and_detail_still_has_context(
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings { actor_burst: 100_000, ..Default::default() })]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, task) = common::bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread: Uuid = sqlx::query_scalar("SELECT thread_id FROM tasks WHERE id = $1")
		.bind(task)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, created) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{created}");
	let id: Uuid = sqlx::query_scalar("SELECT id FROM task_executions WHERE task_id = $1")
		.bind(task)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, detail) = common::request(
		&app,
		&token,
		"GET",
		&format!("/api/executions/{id}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{detail}");
	let full = &detail["run"];
	assert!(full["context"].is_object(), "{detail}");
	for path in [
		"/api/state".to_owned(),
		format!("/api/tasks/{task}/executions"),
		format!("/api/threads/{thread}/executions"),
	] {
		let (status, response) = common::request(&app, &token, "GET", &path, Value::Null).await;
		assert_eq!(status, 200, "{path}: {response}");
		let rows = if path == "/api/state" {
			&response["runs"]
		} else {
			&response["items"]
		};
		let run = rows
			.as_array()
			.unwrap()
			.iter()
			.find(|row| row["id"] == id.to_string())
			.unwrap();
		assert!(run.get("context").is_none(), "{path}: {run}");
		for field in ["id", "state", "recovery", "state_version"] {
			assert_eq!(run[field], full[field], "{path}: {field}");
		}
		assert_eq!(
			run["input_tokens"],
			full["context"]["usage"]["input_tokens"]
		);
		assert_eq!(
			run["output_tokens"],
			full["context"]["usage"]["output_tokens"]
		);
		let calls = full["context"]["history"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|entry| entry["event"]["kind"] == "tool")
			.count();
		assert_eq!(run["tool_calls"], calls);
	}
	common::cleanup(f, &url, &schema).await;
}

#[allow(unused_imports)]
use aidash_server_test_support::statements;

/// A single result can still have many shared dependencies before pagination.
#[rstest::rstest]
#[tokio::test]
async fn task_run_list_and_detail_bound_sql_round_trips_and_respect_revocation(
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings { actor_burst: 100_000, ..Default::default() })]
	fixture: common::ApplicationFixture,
) {
	use aidash_application::tenancy::TEST_FIXTURE;
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder as _};
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut bundle, token, root) = common::bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, root).await
	})
	.await
	.unwrap()
	.thread_id;
	let claim = async |title: &str| {
		let (status, task) = common::post(
			&app,
			&token,
			&format!("/api/threads/{thread}/tasks"),
			json!({"title":title,"description":"Dependency","parent_id":root}),
		)
		.await;
		assert_eq!(status, 200, "{task}");
		let id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
		let (status, body) = common::post(
			&app,
			&token,
			&format!("/api/tasks/{id}/claim"),
			json!({"revision":task["revision"],"agent":{"id":"research","version":"1.0.0"}}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		let (status, body) = common::request(
			&app,
			&token,
			"GET",
			&format!("/api/tasks/{id}/executions"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{body}");
		let run: Uuid = serde_json::from_value(body["items"][0]["id"].clone()).unwrap();
		(id, run)
	};
	let (task, reader) = claim("Reader").await;
	let (_, producer) = claim("Task producer").await;
	let (_, leaf) = claim("Shared source").await;
	let reads = "authorization_run_reads";
	let outputs = "authorization_run_outputs";
	let edge = async |table: &str, run: Uuid, kind: &str, id: Uuid| {
		let query = Query::insert()
			.into_table(Alias::new(table))
			.columns(
				[
					"run_id",
					"tenant",
					"thread_id",
					"resource_kind",
					"resource_id",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(run),
				Expr::value("acme"),
				Expr::value(thread),
				Expr::value(kind),
				Expr::value(id),
			])
			.to_string(PostgresQueryBuilder);
		sqlx::query(&query)
			.execute(f.store.pool.fixture_driver())
			.await
			.unwrap();
	};
	// What a Run read was delivered to it first (ADR 0221).
	let read = async |run: Uuid, kind: &str, id: Uuid| {
		let query = Query::insert()
			.into_table(Alias::new("authorization_run_inputs"))
			.columns(
				[
					"run_id",
					"tenant",
					"thread_id",
					"resource_kind",
					"resource_id",
					"walk",
					"created_at",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(run),
				Expr::value("acme"),
				Expr::value(thread),
				Expr::value(kind),
				Expr::value(id),
				Expr::value("producer"),
				Expr::value(chrono::Utc::now()),
			])
			.to_string(PostgresQueryBuilder);
		sqlx::query(&query)
			.execute(f.store.pool.fixture_driver())
			.await
			.unwrap();
		edge(reads, run, kind, id).await;
	};
	edge(outputs, producer, "task", task).await;
	read(reader, "run", leaf).await;
	read(producer, "run", leaf).await;
	let add_message = async || {
		let message = f
			.store
			.message_record(
				&TEST_FIXTURE,
				thread,
				"alice",
				"Shared source",
				Some(&format!("shared-source:{}", Uuid::new_v4())),
			)
			.await
			.unwrap();
		edge(outputs, leaf, "message", message.id).await;
		for run in [producer, reader] {
			read(run, "message", message.id).await;
		}
		message.id
	};
	let shared = add_message().await;
	let list = format!("/api/tasks/{task}/executions");
	let detail = format!("/api/executions/{reader}");
	let measure = async |path: &str| {
		let (status, body) = common::request(&app, &token, "GET", path, Value::Null).await;
		assert_eq!(status, 200, "{body}");
		// The SQL subscriber is scoped to this future. Dispatch the measured
		// request through the same production router on the recorder's thread.
		let request = http::Request::get(path)
			.header("authorization", format!("Bearer {token}"))
			.body(bytes::Bytes::new())
			.unwrap();
		let (response, sql) = statements::recorded(app.clone().native_oneshot(request)).await;
		assert_eq!(response.unwrap().status.as_u16(), 200);
		if path == list {
			assert_eq!(body["items"].as_array().unwrap().len(), 1);
			assert_eq!(body["items"][0]["id"], json!(reader));
		} else {
			assert_eq!(body["run"]["id"], json!(reader));
			let journal_reads = sql
				.iter()
				.filter(|statement| statement.contains("run_context_journals"))
				.count();
			assert_eq!(journal_reads, 1, "detail should read the journal row once");
		}
		assert!(!sql.is_empty());
		sql.len()
	};
	let small = [measure(&list).await, measure(&detail).await];
	for _ in 0..32 {
		add_message().await;
	}
	let large = [measure(&list).await, measure(&detail).await];
	eprintln!(
		"Provenance SQL statements [list, detail] with 1 and 33 messages: {small:?} {large:?}"
	);
	for (few, many) in small.into_iter().zip(large) {
		assert!(many <= few + 4, "one shared message: {few}, 33: {many}");
	}

	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-shared-source", "effect":"deny", "subjects":{"ids":["alice"]},
		"actions":["message.read"], "resources":{"kinds":["message"],"ids":[shared]}
	}));
	common::replace_policy(&f.store, "acme", bundle).await;
	for path in [&list, &detail] {
		let (status, body) = common::request(&app, &token, "GET", path, Value::Null).await;
		assert_eq!(status, 403, "{path} {body}");
	}
	common::cleanup(f, &url, &schema).await;
}
