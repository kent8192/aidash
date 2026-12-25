#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use common::upstream_fixtures;
use futures_util::{FutureExt, future::BoxFuture};
use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};
use upstream_fixtures::{async_upstream, reply};
#[path = "../../execution/tests/support/fixtures.rs"]
mod common;
use aidash_server::{
	domain::{NewTask, qualified_agent},
	harness::Harness,
};
use common::*;
use serde_json::{Value, json};

#[rstest::rstest]
#[tokio::test]
async fn guarded_child_summary_pages_minimal_visible_rows(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut bundle, token, parent_id) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let parent = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, parent_id).await
	})
	.await
	.unwrap();
	for index in 0..102 {
		f.store
			.create_task(
				&TEST_FIXTURE,
				parent.thread_id,
				&NewTask {
					task_model: None,
					title: format!("Large child {index}"),
					description: "bounded summary payload ".repeat(2_500),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: Some(parent_id),
				},
				"alice",
				None,
			)
			.await
			.unwrap();
	}
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::All],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("status"), "ABANDONED")
				.and_where(
					reinhardt::query::Expr::col("thread_id")
						.eq(reinhardt::query::Expr::value(parent.thread_id)),
				)
				.and_where(
					reinhardt::query::Expr::col("parent_id")
						.eq(reinhardt::query::Expr::value(parent_id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
		"SELECT id FROM tasks WHERE thread_id = $1 AND parent_id = $2 ORDER BY id",
	)
	.bind(parent.thread_id)
	.bind(parent_id)
	.fetch_all(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let open_children = [ids[ids.len() - 2], ids[ids.len() - 1]];
	let sorted_open = aidash_server::database::lock_order::SortedIds::new(open_children);
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		sorted_open
			.iter()
			.copied()
			.map(aidash_server::database::lock_order::LockKey::Uuid)
			.collect(),
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("status"), "OPEN")
				.and_where(
					reinhardt::query::Expr::col("id").is_in(
						sorted_open
							.iter()
							.copied()
							.map(reinhardt::query::Expr::value),
					),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let authorization = aidash_server::authorization::Authorization {
		pool: f.store.pool.clone(),
	};
	let aidash_server::authorization::identity::Actor::Subject(identity) =
		aidash_server::database::test_root(async |outside| {
			authorization.authenticate(outside, &token).await
		})
		.await
		.unwrap()
	else {
		panic!("subject required")
	};
	let scope = aidash_server::authorization::thread::Threads {
		store: f.store.clone(),
		identity,
	};
	let summary =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			scope
				.child_task_summary(outside, parent.thread_id, parent_id)
				.await
		}))
		.await
		.unwrap();
	assert!(summary.has_pending && !summary.has_failed);

	for id in open_children {
		bundle["policies"].as_array_mut().unwrap().push(json!({
			"id":format!("deny-child-{id}"),
			"effect":"deny",
			"subjects":{"ids":["alice"]},
			"actions":["task.read"],
			"resources":{"kinds":["task"],"ids":[id]}
		}));
	}
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	let summary =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			scope
				.child_task_summary(outside, parent.thread_id, parent_id)
				.await
		}))
		.await
		.unwrap();
	assert!(!summary.has_pending && !summary.has_failed);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn task_and_message_denials_filter_aggregate_events_and_run_details(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut bundle, token, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	// Keep the denied Task payload distinct from the readable Thread request.
	{
		use aidash_server::apps::workspaces::models::Task;
		use reinhardt::db::orm::Model;
		let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let mut row = Task::objects()
			.filter(Task::field_id().eq(task))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		row.description = "private-task-content".into();
		Task::objects()
			.save_with_executor(&mut *tx, &row)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	let task_record = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap();
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/tasks/{task}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}})
		)
		.await
		.0,
		200
	);
	Harness {
		federation: f.clone(),
	}
	.worker_once()
	.await
	.unwrap();
	let source = f
		.store
		.message_record(
			&TEST_FIXTURE,
			task_record.thread_id,
			&qualified_agent(
				&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
				"research",
				"1.0.0",
			),
			"private-source-content",
			Some("resource-test-source"),
		)
		.await
		.unwrap();
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/threads/{}/channel-messages", task_record.thread_id),
			json!({"content":"private-message-content","idempotency_key":uuid::Uuid::new_v4()})
		)
		.await
		.0,
		200
	);
	let (_, before) = common::get(
		&app,
		&token,
		&format!("/api/threads/{}", task_record.thread_id),
	)
	.await;
	assert!(before["tasks"].to_string().contains("private-task-content"));
	let message = before["messages"]
		.as_array()
		.unwrap()
		.iter()
		.find(|message| message["content"] == "private-message-content")
		.unwrap()["id"]
		.as_str()
		.unwrap();
	for (kind, id) in [
		("task", task.to_string()),
		("message", source.id.to_string()),
		("message", message.to_owned()),
	] {
		bundle["policies"].as_array_mut().unwrap().push(json!({"id":format!("deny-{id}"),"effect":"deny","subjects":{"ids":["alice"]},"actions":[format!("{kind}.read")],"resources":{"kinds":[kind],"ids":[id]}}));
	}
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	for path in [
		"/api/state".to_owned(),
		format!("/api/threads/{}", task_record.thread_id),
		format!("/api/events?thread_id={}", task_record.thread_id),
	] {
		let (status, body) = common::get(&app, &token, &path).await;
		assert_eq!(status, 200, "{body}");
		assert!(
			!body.to_string().contains("private-source-content"),
			"source leaked through {path}"
		);
		assert!(
			!body.to_string().contains("private-message-content"),
			"message leaked through {path}"
		);
		assert!(
			!body.to_string().contains("private-task-content"),
			"task leaked through {path}"
		);
	}
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(
		common::get(&app, &token, &format!("/api/executions/{}", run.id))
			.await
			.0,
		403
	);
	let (_, snapshot) = common::get(
		&app,
		&token,
		&format!("/api/threads/{}", task_record.thread_id),
	)
	.await;
	assert_eq!(snapshot["tasks"], json!([]));
	// The conducted Thread records its request as a message the reader may see;
	// only the denied Task, message and source leave the snapshot.
	assert!(
		!snapshot["messages"]
			.to_string()
			.contains("private-message-content"),
		"the denied message stayed in the Thread snapshot"
	);
	assert!(
		!snapshot["messages"]
			.to_string()
			.contains("private-source-content"),
		"the denied source stayed in the Thread snapshot"
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn hidden_task_cannot_be_claimed_or_used_as_a_dependency(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut bundle, token, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	// A top-level Thread starts from its request and refuses a new Root Task, so
	// the Task this reader may not see is a child of the Root Task, and both
	// probes below are children the reader may reach.
	let (status, hidden) = common::post(
		&app,
		&token,
		&format!("/api/threads/{thread}/tasks"),
		json!({"title":"Hidden","description":"Hidden relationship","parent_id":task}),
	)
	.await;
	assert_eq!(status, 200, "{hidden}");
	let hidden: uuid::Uuid = serde_json::from_value(hidden["id"].clone()).unwrap();
	bundle["policies"].as_array_mut().unwrap().push(json!({"id":"deny-task","effect":"deny","subjects":{"ids":["alice"]},"actions":["task.read"],"resources":{"kinds":["task"],"ids":[hidden]}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/tasks/{hidden}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}})
		)
		.await
		.0,
		403
	);
	for (field, hidden_ref) in [
		("parent_id", json!(hidden)),
		("dependencies", json!([hidden])),
	] {
		let mut input =
			json!({"title":"Probe","description":"Hidden relationship","parent_id":task});
		input[field] = hidden_ref;
		let (status, body) =
			common::post(&app, &token, &format!("/api/threads/{thread}/tasks"), input).await;
		assert_eq!(status, 403, "{field}: {body}");
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, hidden)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"OPEN"
	);
	// The Root Task and the hidden child; both probes were refused.
	assert_eq!(
		test_root(async |outside| f.store.tasks(outside, &TEST_FIXTURE, Some(thread)).await)
			.await
			.unwrap()
			.len(),
		2
	);
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn recorded_source_revocation_hides_journals_and_pauses_before_provider_io(
	#[future(awt)]
	#[from(retained_snapshot_revocation_provider)]
	fixture: RetainedSnapshotRevocationProvider,
) {
	retained_snapshot_revocation(fixture, false).await;
}

#[rstest::rstest]
#[tokio::test]
async fn thread_event_revocation_hides_journals_and_pauses_before_provider_io(
	#[future(awt)]
	#[from(retained_snapshot_revocation_provider)]
	fixture: RetainedSnapshotRevocationProvider,
) {
	retained_snapshot_revocation(fixture, true).await;
}
async fn retained_snapshot_revocation(
	fixture: RetainedSnapshotRevocationProvider,
	events_only: bool,
) {
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();
	let calls = fixture.calls;
	let (mut bundle, token, task) = bootstrap(&f, &app, &endpoint).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/tasks/{task}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}})
		)
		.await
		.0,
		200
	);
	let worker = Harness {
		federation: f.clone(),
	};
	worker.worker_once().await.unwrap();
	for index in 0..25 {
		f.store
			.message_record(
				&TEST_FIXTURE,
				thread,
				&qualified_agent(
					&aidash_domain::nodes::NodeAddress::derived(
						f.config.deployment.as_str(),
						"acme",
					),
					"research",
					"1.0.0",
				),
				"unrelated",
				Some(&format!("unrelated-source-{index}")),
			)
			.await
			.unwrap();
	}
	let source = f
		.store
		.message_record(
			&TEST_FIXTURE,
			thread,
			&qualified_agent(
				&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
				"research",
				"1.0.0",
			),
			&format!(
				"protected source: {} private-source-content",
				"x".repeat(600)
			),
			Some("source-revoke"),
		)
		.await
		.unwrap();
	worker.worker_once().await.unwrap();
	worker.worker_once().await.unwrap();
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert!(run.context.to_string().contains("private-source-content"));
	let authorization = aidash_server::authorization::Authorization {
		pool: f.store.pool.clone(),
	};
	let aidash_server::authorization::identity::Actor::Subject(identity) =
		aidash_server::database::test_root(async |outside| {
			authorization.authenticate(outside, &token).await
		})
		.await
		.unwrap()
	else {
		panic!("subject required")
	};
	let scope = aidash_server::authorization::thread::Threads {
		store: f.store.clone(),
		identity,
	};
	let (buffered, allowed_before) =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			let buffered = scope.events(outside, 0, Some(thread), 500).await?;
			let protected = buffered
				.iter()
				.find(|event| event.kind == "tool.completed")
				.unwrap();
			let allowed = scope.can_emit(outside, protected).await?;
			Ok::<_, aidash_server::Error>((buffered, allowed))
		}))
		.await
		.unwrap();
	let protected = buffered
		.iter()
		.find(|event| event.kind == "tool.completed")
		.unwrap();
	assert!(allowed_before);
	let denial = if events_only {
		json!({"id":"revoke-events","effect":"deny","subjects":{"ids":["alice"]},"actions":["thread.events"],"resources":{"kinds":["thread"],"ids":[thread]}})
	} else {
		json!({"id":"revoke-source","effect":"deny","subjects":{"ids":["alice"]},"actions":["message.read"],"resources":{"kinds":["message"],"ids":[source.id]}})
	};
	bundle["policies"].as_array_mut().unwrap().push(denial);
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	assert!(
		!aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			scope.can_emit(outside, protected).await
		}))
		.await
		.unwrap(),
		"buffered raw journals must be rechecked"
	);
	assert_eq!(
		common::get(&app, &token, &format!("/api/executions/{}", run.id))
			.await
			.0,
		403
	);
	if !events_only {
		for path in [
			"/api/state".to_owned(),
			format!("/api/threads/{thread}"),
			format!("/api/events?thread_id={thread}"),
		] {
			let (status, body) = common::get(&app, &token, &path).await;
			assert_eq!(status, 200, "{body}");
			assert!(
				!body.to_string().contains("private-source-content"),
				"{path}"
			);
		}
	}
	worker.worker_once().await.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.control
		.as_str(),
		"PAUSED"
	);
	assert_eq!(calls.load(Ordering::SeqCst), 1);
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn stored_message_author_controls_visibility_and_forged_authorship_is_rejected(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut bundle, alice, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	bundle["subjects"]["bob"] = json!({"kind":"user"});
	bundle["policies"].as_array_mut().unwrap().push(json!({"id":"private-bob-message","effect":"deny","subjects":{"ids":["alice"]},"actions":["message.read"],"resources":{"kinds":["message"]},"condition":{"op":"eq","left":{"source":"resource","path":"/created_by"},"right":{"source":"literal","value":"bob"}}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	let bob = common::issued_credential(&f.store, "acme", "bob").await;
	let bob = bob["token"].as_str().unwrap();
	let path = format!("/api/threads/{thread}/channel-messages");
	let authorization = format!("Bearer {bob}");
	// Keep the shared
	// anonymous client free of default credentials so later Alice requests stay isolated.
	let rejected = async {
		let client = &(app.client());
		let mut request = client
			.request(http::Method::POST, &path)
			.body(bytes::Bytes::copy_from_slice(
				json!({"content":"bob-private","sender":"alice","idempotency_key":uuid::Uuid::new_v4()})
					.to_string()
					.as_bytes(),
			))
			.header(http::header::CONTENT_TYPE, "application/json");
		request = request.header("Authorization", authorization.as_str());
		request.send().await
	}
	.await
	.unwrap();
	assert_eq!(rejected.status_code(), 422);
	assert!(
		std::str::from_utf8(rejected.body())
			.unwrap()
			.contains("unknown field `sender`"),
		"forged authorship must retain the existing text rejection"
	);
	assert_eq!(
		common::post(
			&app,
			bob,
			&path,
			json!({"content":"bob-private","idempotency_key":uuid::Uuid::new_v4()})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		common::post(
			&app,
			&alice,
			&path,
			json!({"content":"alice-visible","idempotency_key":uuid::Uuid::new_v4()})
		)
		.await
		.0,
		200
	);
	let (_, snapshot) = common::get(&app, &alice, &format!("/api/threads/{thread}")).await;
	assert!(snapshot.to_string().contains("alice-visible"));
	assert!(!snapshot.to_string().contains("bob-private"));
	// The Thread request and the message Alice wrote; Bob's private one is hidden.
	assert_eq!(snapshot["messages"].as_array().unwrap().len(), 2);
	let (_, snapshot) = common::get(&app, bob, &format!("/api/threads/{thread}")).await;
	assert!(snapshot.to_string().contains("bob-private"));
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn denied_new_task_read_rolls_back_creation_but_retains_the_decision(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut bundle, token, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	bundle["policies"].as_array_mut().unwrap().push(json!({"id":"deny-new-task","effect":"deny","subjects":{"ids":["alice"]},"actions":["task.read"],"resources":{"kinds":["task"]},"condition":{"op":"eq","left":{"source":"resource","path":"/created_by"},"right":{"source":"literal","value":"alice"}}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/threads/{thread}/tasks"),
			json!({"title":"Blocked new task","description":"Must roll back","parent_id":task})
		)
		.await
		.0,
		403
	);
	assert_eq!(
		test_root(async |outside| f.store.tasks(outside, &TEST_FIXTURE, Some(thread)).await)
			.await
			.unwrap()
			.len(),
		1
	);
	assert!(
		!test_root(async |outside| f
			.store
			.events(outside, &TEST_FIXTURE, 0, Some(thread), 100)
			.await)
		.await
		.unwrap()
		.iter()
		.any(|e| e.data.to_string().contains("Blocked new task"))
	);
	let denied: i64 = sqlx::query_scalar(
		&reinhardt::query::Query::select()
			.expr(reinhardt::query::Expr::cust("COUNT(*)"))
			.from(reinhardt::query::Alias::new("authorization_decisions"))
			.and_where(reinhardt::query::Expr::cust(
				"action = 'task.read' AND decision ->> 'allowed' = 'false'",
			))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(denied > 0);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn cyclic_journal_dependencies_terminate_and_propagate_revocation(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut bundle, token, first) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, first).await
	})
	.await
	.unwrap()
	.thread_id;
	let (_, second) = common::post(
		&app,
		&token,
		&format!("/api/threads/{thread}/tasks"),
		json!({"title":"Second","description":"Second journal","parent_id":first}),
	)
	.await;
	for id in [first.to_string(), second["id"].as_str().unwrap().into()] {
		assert_eq!(
			common::post(
				&app,
				&token,
				&format!("/api/tasks/{id}/claim"),
				json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}})
			)
			.await
			.0,
			200
		);
	}
	use aidash_server::apps::identity::models::{
		AuthorizationRunInput, AuthorizationRunRead, states::AuthorizationRunReadResourceKind,
	};
	use reinhardt::db::orm::Model;

	let mut journal = aidash_server::context::Context::default();
	for _ in 0..512 {
		journal.push(
			aidash_server::context::ContextEvent::ModelMediaObservation {
				text: "private journal content".repeat(16),
				through_seq: None,
				truncated: false,
			},
		);
	}
	let mut runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	// The transaction below locks them in this order (ADR 0256).
	runs.sort_by_key(|run| run.id);
	assert_eq!(runs.len(), 2);
	f.store
		.pool
		.atomic(&TEST_FIXTURE, async |db| {
			let mut updated = 0;
			for run in &runs {
				let mut context = run.context.clone();
				context.history = journal.history.clone();
				context.journal = journal.journal;
				let context_value = json!(context);
				updated += aidash_server::database::lock_order::execute_update_for_mode(
					db,
					aidash_server::database::lock_order::LockResource::TaskExecutions,
					vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
					aidash_server::database::lock_order::LockMode::Update,
					true,
					|update| {
						update
							.value(reinhardt::query::Alias::new("context"), context_value)
							.and_where(
								reinhardt::query::Expr::col("id")
									.eq(reinhardt::query::Expr::value(run.id)),
							);
					},
				)
				.await
				.unwrap();
			}
			assert_eq!(
				updated, 2,
				"both valid Run contexts retain the cyclic journal fixture"
			);
			// Build the cycle in the current schema. Existing-data migration is outside
			// this reset migration, but recursive visibility and revocation remain required.
			for (run, source) in [(runs[0].id, runs[1].id), (runs[1].id, runs[0].id)] {
				let read = AuthorizationRunRead::build()
					.tenant("acme")
					.run_id(run)
					.thread_id(thread)
					.resource_kind(AuthorizationRunReadResourceKind::Run)
					.resource_id(source)
					.finish();
				AuthorizationRunRead::objects()
					.create_with_conn(db, &read)
					.await
					.unwrap();
				// A read counts only if its Run received the content, and a reader
				// then follows it to the Run that wrote it.
				let input = AuthorizationRunInput::build()
					.run_id(run)
					.resource_kind(AuthorizationRunReadResourceKind::Run)
					.resource_id(source)
					.tenant("acme")
					.thread_id(thread)
					.walk("producer")
					.finish();
				AuthorizationRunInput::objects()
					.create_with_conn(db, &input)
					.await
					.unwrap();
			}
			assert_eq!(
				AuthorizationRunRead::objects()
					.filter(
						AuthorizationRunRead::field_resource_kind()
							.eq(AuthorizationRunReadResourceKind::Run)
					)
					.count_with_db(db)
					.await
					.unwrap(),
				2
			);
			Ok(())
		})
		.await
		.unwrap();
	for index in 0..100 {
		test_root(async |outside| {
			f.store
				.emit(
					outside,
					&TEST_FIXTURE,
					Some(thread),
					"execution.updated",
					json!({"run_id":runs[index % 2].id}),
				)
				.await
		})
		.await
		.unwrap();
	}
	for _ in 0..3 {
		let started = std::time::Instant::now();
		let (status, state) = tokio::time::timeout(
			std::time::Duration::from_secs(10),
			common::get(&app, &token, "/api/state"),
		)
		.await
		.expect("Tenant state polling must remain responsive with retained Run journals");
		eprintln!(
			"Tenant state with cyclic Run journals: {:?}",
			started.elapsed()
		);
		assert_eq!(status, 200, "{state}");
		assert_eq!(state["runs"].as_array().unwrap().len(), 2);
		assert_eq!(state["events"].as_array().unwrap().len(), 100);
	}
	for run in &runs {
		assert_eq!(
			tokio::time::timeout(
				std::time::Duration::from_secs(3),
				common::get(&app, &token, &format!("/api/executions/{}", run.id))
			)
			.await
			.unwrap()
			.0,
			200
		);
	}
	bundle["policies"].as_array_mut().unwrap().push(json!({"id":"cycle-source-revoked","effect":"deny","subjects":{"ids":["alice"]},"actions":["task.read"],"resources":{"kinds":["task"],"ids":[first]}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	let (status, state) = common::get(&app, &token, "/api/state").await;
	assert_eq!(status, 200, "{state}");
	assert_eq!(state["runs"], json!([]));
	assert!(
		!state["events"]
			.as_array()
			.unwrap()
			.iter()
			.any(|event| event["kind"] == "execution.updated")
	);
	for run in &runs {
		assert_eq!(
			common::get(&app, &token, &format!("/api/executions/{}", run.id))
				.await
				.0,
			403
		);
	}
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn worker_continues_with_visible_subset_and_never_sends_denied_records(
	#[future(awt)]
	#[from(worker_continues_with_visible_subset_and_never_sends_denied_records_provider)]
	fixture: WorkerContinuesWithVisibleSubsetAndNeverSendsDeniedRecordsProvider,
) {
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();
	let calls = fixture.calls;
	let (mut bundle, token, task) = bootstrap(&f, &app, &endpoint).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/tasks/{task}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}})
		)
		.await
		.0,
		200
	);
	let worker = Harness {
		federation: f.clone(),
	};
	worker.worker_once().await.unwrap();
	let source = f
		.store
		.message_record(
			&TEST_FIXTURE,
			thread,
			&qualified_agent(
				&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
				"research",
				"1.0.0",
			),
			"hidden-provider-source",
			Some("hidden-provider-source"),
		)
		.await
		.unwrap();
	// Stage a historical Thread record. The composer also delivers new input
	// to the active Run, which has its own authority boundary.
	let hidden_message = f
		.store
		.message_record(
			&TEST_FIXTURE,
			thread,
			"alice",
			"hidden-message",
			Some("hidden-message"),
		)
		.await
		.unwrap()
		.id;
	let visible_message = f
		.store
		.message_record(
			&TEST_FIXTURE,
			thread,
			"alice",
			"visible-provider-source",
			Some("visible-provider-source"),
		)
		.await
		.unwrap()
		.id;
	bundle["policies"].as_array_mut().unwrap().push(json!({"id":"hide-source","effect":"deny","subjects":{"ids":["alice"]},"actions":["message.read"],"resources":{"kinds":["message"],"ids":[source.id]}}));
	bundle["policies"].as_array_mut().unwrap().push(json!({"id":"hide-messages","effect":"deny","subjects":{"ids":["alice"]},"actions":["message.read"],"resources":{"kinds":["message"],"ids":[hidden_message]}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	for _ in 0..6 {
		worker.worker_once().await.unwrap();
	}
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.phase().as_str(), "COMPLETED");
	assert_eq!(calls.load(Ordering::SeqCst), 1);
	assert_eq!(
		common::get(&app, &token, &format!("/api/executions/{}", run.id))
			.await
			.0,
		200
	);
	let hidden: i64 = {
		let query_bind_1 = source.id;
		let query_bind_2 = hidden_message;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from(reinhardt::query::Alias::new("authorization_run_reads"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(resource_id = ? OR resource_id = ?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(hidden, 0);
	let snapshot = aidash_server::database::test_root(async |outside| {
		f.store.snapshot(outside, &TEST_FIXTURE, thread).await
	})
	.await
	.unwrap();
	let output = snapshot
		.messages
		.iter()
		.find(|message| message.completion.is_some() && message.content == "Visible work completed")
		.unwrap();
	let recorded: i64 = {
		let query_bind_1 = run.id;
		let query_bind_2 = output.id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from(reinhardt::query::Alias::new("authorization_run_reads"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(run_id = ? AND resource_kind = 'message' AND resource_id = ?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(
		recorded, 1,
		"the Completion Message retains its read requirements"
	);
	bundle["policies"].as_array_mut().unwrap().push(json!({"id":"deny-consumed-source","effect":"deny","subjects":{"ids":["alice"]},"actions":["message.read"],"resources":{"kinds":["message"],"ids":[visible_message]}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":2,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		common::get(&app, &token, &format!("/api/executions/{}", run.id))
			.await
			.0,
		403
	);
	let (status, state) = common::get(&app, &token, "/api/state").await;
	assert_eq!(status, 200);
	assert!(state["runs"].as_array().unwrap().is_empty());
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case::default_node(false, false)]
#[case::named_node(true, false)]
#[case::sibling_metadata(true, true)]
#[tokio::test]
async fn discovered_registry_entries_remain_live_journal_dependencies(
	#[case] named_node: bool,
	#[case] sibling_metadata: bool,
	#[future(awt)]
	#[from(discovered_registry_entries_remain_live_journal_dependencies_provider)]
	fixture: DiscoveredRegistryEntriesRemainLiveJournalDependenciesProvider,
) {
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();
	let _calls = fixture.calls;
	let (mut bundle, token, mut task) =
		common::bootstrap_unassigned(&f, &app, &endpoint, false, false).await;
	let mut entry = aidash_server::database::test_root(async |outside| {
		f.registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				"research",
				"1.0.0",
			)
			.await
	})
	.await
	.unwrap();
	let default_node = common::default_node(&f.store, "acme").await.node;
	let node = if named_node {
		let node = f
			.config
			.deployment
			.node(common::second_node_in(f.store.pool.fixture_driver(), "acme").await);
		common::approve_agent_on(&f, "acme", &entry, &node).await;
		bundle = serde_json::to_value(
			aidash_server::database::test_root(async |outside| {
				aidash_server::authorization::Authorization {
					pool: f.store.pool.clone(),
				}
				.snapshot(outside, "acme")
				.await
			})
			.await
			.unwrap()
			.bundle,
		)
		.unwrap();
		let (status, thread) = common::post(
			&app,
			&token,
			"/api/threads",
			json!({"title":"Named Node discovery","request":"Use approved tools","target_kind":"node","target":{"id":node.node,"version":"1"}}),
		)
		.await;
		assert_eq!(status, 200, "{thread}");
		task = serde_json::from_value(thread["task"]["id"].clone()).unwrap();
		node.node
	} else {
		default_node.clone()
	};
	entry.id = "discovered-only".into();
	entry.capabilities = vec!["journal.discovery".into()];
	entry.binding_normalization = None;
	entry
		.description
		.insert("en".into(), "discovered-private-metadata".into());
	test_root(async |outside| {
		f.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				entry,
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":node,"entry":{"id":"discovered-only","version":"1.0.0"},"expected_revision":0,"enabled":true,"scope":"node"}))
		.await
		.0,
		200
	);
	if sibling_metadata {
		assert_eq!(
			common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":default_node,"entry":{"id":"discovered-only","version":"1.0.0"},"expected_revision":0,"enabled":true,"scope":"node"}))
			.await
			.0,
			200
		);
	}
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/tasks/{task}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}})
		)
		.await
		.0,
		200
	);
	let worker = Harness {
		federation: f.clone(),
	};
	for _ in 0..12 {
		worker.worker_once().await.unwrap();
	}
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.phase().as_str(), "COMPLETED");
	let path = format!("/api/executions/{}", run.id);
	let (status, journal) = common::get(&app, &token, &path).await;
	assert_eq!(status, 200);
	assert!(journal.to_string().contains("discovered-private-metadata"));
	let tracked: i64 = {
		let query_bind_1 = run.id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from(reinhardt::query::Alias::new(
					"authorization_run_registry_reads",
				))
				.and_where(SimpleExpr::CustomWithExpr(
					"(run_id = ? AND entry_id = 'discovered-only')".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(tracked, 1);
	// People's discovery still returns the whole definition.
	let (status, found) = common::post(
		&app,
		&token,
		"/api/discover",
		json!({"capability":"journal.discovery"}),
	)
	.await;
	assert_eq!(status, 200, "{found}");
	let found = found["agents"]
		.as_array()
		.unwrap()
		.iter()
		.find(|agent| agent["entity"]["id"] == "discovered-only")
		.unwrap_or_else(|| panic!("discovered-only is offered: {found}"));
	assert!(found["entity"].get("config").is_some(), "{found}");
	let remote: i64 = sqlx::query_scalar(
		&reinhardt::query::Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(reinhardt::query::Alias::new(
				"authorization_run_remote_reads",
			))
			.and_where(Expr::col(reinhardt::query::Alias::new("run_id")).eq(Expr::value(run.id)))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		remote,
		if sibling_metadata { 1 } else { 0 },
		"only a sibling Node's metadata uses remote registry dependencies"
	);
	if sibling_metadata {
		// The sibling is a Node of the same Tenant: its read is decided by policy alone.
		let same_tenant: bool = sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(Expr::col(reinhardt::query::Alias::new("same_tenant")))
				.from(reinhardt::query::Alias::new(
					"authorization_run_remote_reads",
				))
				.and_where(
					Expr::col(reinhardt::query::Alias::new("run_id")).eq(Expr::value(run.id)),
				)
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		assert!(same_tenant);
		// The recorded metadata is the whole definition even though the model saw only a card.
		let recorded: Value = sqlx::query_scalar(
			"SELECT metadata FROM authorization_run_remote_reads WHERE run_id = $1",
		)
		.bind(run.id)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
		assert!(recorded.get("config").is_some(), "{recorded}");
	}
	// Act: rebuild the HTTP application over persisted reads before changing policy.
	drop(app);
	let app = common::application(f.clone()).await;
	assert_eq!(
		common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":node,"entry":{"id":"discovered-only","version":"1.0.0"},"expected_revision":1,"enabled":false,"scope":"node"}))
		.await
		.0,
		200
	);
	// A Catalog Approval decides use, not who reads what the Run produced (#769): the Run only
	// listed the version, so withdrawing it hides nothing.
	assert_eq!(common::get(&app, &token, &path).await.0, 200);
	assert_eq!(
		common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":node,"entry":{"id":"discovered-only","version":"1.0.0"},"expected_revision":2,"enabled":true,"scope":"node"}))
		.await
		.0,
		200
	);
	assert_eq!(common::get(&app, &token, &path).await.0, 200);
	if sibling_metadata {
		for (revision, enabled, expected_status) in [(1, false, 200), (2, true, 200)] {
			assert_eq!(
				common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":default_node,"entry":{"id":"discovered-only","version":"1.0.0"},"expected_revision":revision,"enabled":enabled,"scope":"node"}))
				.await
				.0,
				200
			);
			assert_eq!(common::get(&app, &token, &path).await.0, expected_status);
		}
	}
	if sibling_metadata {
		// The sibling is a Node of the same Tenant, so deleting it hides nothing: policy decides
		// the read, with no route to it to prove (#769).
		for (path, body) in [
			(
				format!("/api/tenants/acme/nodes/{node}/default"),
				Value::Null,
			),
			(
				format!("/api/tenants/acme/nodes/{default_node}/deletion"),
				json!({"confirmation":default_node}),
			),
		] {
			let (status, body) = common::administer_node(&f, "acme", &path, body).await;
			assert_eq!(status, 200, "{body}");
		}
		assert_eq!(common::get(&app, &token, &path).await.0, 200);
	}
	bundle["policies"].as_array_mut().unwrap().push(json!({"id":"hide-discovered-registry","effect":"deny","subjects":{"ids":["alice"]},"actions":["registry.read"],"resources":{"kinds":["agent"],"ids":["discovered-only"]}}));
	common::replace_policy(&f.store, "acme", bundle.clone()).await;
	assert_eq!(common::get(&app, &token, &path).await.0, 403);
	drop(server);
	cleanup(f, &url, &schema).await;
}

use reinhardt::query::QueryStatementBuilder;

use reinhardt::query::ExprTrait;

use reinhardt::query::Expr;

use reinhardt::query::SimpleExpr;

#[rstest::fixture]
fn retained_snapshot_revocation_provider_calls() -> Arc<AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn retained_snapshot_revocation_provider_router(
	#[from(retained_snapshot_revocation_provider_calls)] calls: Arc<AtomicUsize>,
	runtime: common::RuntimeFuture,
) -> upstream_fixtures::RouterFuture {
	async move {


	let f = runtime.await.federation;

	let seen = calls.clone();
	let pool = f.store.pool.fixture_driver().clone();
	let server=reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let body = request.json::<Value>().unwrap();
        let seen=seen.clone();let pool=pool.clone();async move {
            seen.fetch_add(1,Ordering::SeqCst);
            let context: Value = crate::common::captured_context(&body);
            let source_id = context["snapshot"]["thread"]["messages"].as_array().unwrap().iter()
                .find(|message| message["content_preview"].as_str().is_some_and(|preview| preview.starts_with("protected source:")))
                .unwrap()["id"].clone();
            assert!(source_id.is_string());
            assert!(!body.to_string().contains("private-source-content"));
            let sources:i64=sqlx::query_scalar(&reinhardt::query::Query::select().expr(reinhardt::query::Expr::cust("COUNT(*)")).from(reinhardt::query::Alias::new("authorization_run_reads")).and_where(reinhardt::query::Expr::cust("resource_kind = 'message'")).to_string(reinhardt::query::PostgresQueryBuilder)).fetch_one(&pool).await.unwrap();
            assert_eq!(sources,20,"only records exposed by the bounded observation page are tracked before provider I/O");
            reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":"read","type":"function","function":{"name":"thread_read","arguments":json!({"kind":"message","id":source_id}).to_string()}}]}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
        }
    })).into_server_router();



Arc::new(server)}.boxed().shared()
}

struct RetainedSnapshotRevocationProvider {
	application: common::ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	calls: Arc<AtomicUsize>,
}

#[rstest::fixture]
fn retained_snapshot_revocation_provider(
	#[from(retained_snapshot_revocation_provider_calls)] calls: Arc<AtomicUsize>,
	#[from(common::runtime)] _runtime: common::RuntimeFuture,
	#[from(retained_snapshot_revocation_provider_router)]
	#[with(calls.clone(), _runtime.clone())]
	_router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	_server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(),aidash_server::sse::Service::new(Default::default()),Arc::new(|r|r),_runtime.clone())]
	_application: common::ApplicationFuture,
) -> BoxFuture<'static, RetainedSnapshotRevocationProvider> {
	async move {
		RetainedSnapshotRevocationProvider {
			application: _application.await,
			server: _server.await,
			calls,
		}
	}
	.boxed()
}

#[rstest::fixture]
fn worker_continues_with_visible_subset_and_never_sends_denied_records_provider_calls()
-> Arc<AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn worker_continues_with_visible_subset_and_never_sends_denied_records_provider_router(
	#[from(worker_continues_with_visible_subset_and_never_sends_denied_records_provider_calls)]
	calls: Arc<AtomicUsize>,
) -> upstream_fixtures::RouterFuture {
	async move {



	let seen = calls.clone();
	let server=reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let body = request.json::<Value>().unwrap();let seen=seen.clone();async move {
        seen.fetch_add(1,Ordering::SeqCst);
        assert!(!body.to_string().contains("hidden-provider-source"));assert!(!body.to_string().contains("hidden-message"));
        assert!(body.to_string().contains("Use approved tools"));
        assert!(body.to_string().contains("visible-provider-source"));
        reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Visible work completed"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
    }})).into_server_router();



Arc::new(server)}.boxed().shared()
}

struct WorkerContinuesWithVisibleSubsetAndNeverSendsDeniedRecordsProvider {
	application: common::ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	calls: Arc<AtomicUsize>,
}

#[rstest::fixture]
fn worker_continues_with_visible_subset_and_never_sends_denied_records_provider(
	#[from(worker_continues_with_visible_subset_and_never_sends_denied_records_provider_calls)]
	calls: Arc<AtomicUsize>,
	#[from(common::runtime)] _runtime: common::RuntimeFuture,
	#[from(worker_continues_with_visible_subset_and_never_sends_denied_records_provider_router)]
	#[with(calls.clone())]
	_router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	_server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(),aidash_server::sse::Service::new(Default::default()),Arc::new(|r|r),_runtime.clone())]
	_application: common::ApplicationFuture,
) -> BoxFuture<'static, WorkerContinuesWithVisibleSubsetAndNeverSendsDeniedRecordsProvider> {
	async move {
		WorkerContinuesWithVisibleSubsetAndNeverSendsDeniedRecordsProvider {
			application: _application.await,
			server: _server.await,
			calls,
		}
	}
	.boxed()
}

/// The `agent_discover` result inside a model request: the object with `agents` and `errors`,
/// wherever the harness nests it (it travels in the context snapshot's `history`).
fn discovery_result(value: &Value) -> Option<Value> {
	match value {
		Value::String(text) => serde_json::from_str::<Value>(text)
			.ok()
			.and_then(|parsed| discovery_result(&parsed)),
		Value::Array(items) => items.iter().find_map(discovery_result),
		Value::Object(fields) => {
			if fields.contains_key("agents") && fields.contains_key("errors") {
				Some(value.clone())
			} else {
				fields.values().find_map(discovery_result)
			}
		}
		_ => None,
	}
}

#[rstest::fixture]
fn discovered_registry_entries_remain_live_journal_dependencies_provider_calls() -> Arc<AtomicUsize>
{
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn discovered_registry_entries_remain_live_journal_dependencies_provider_router(
	#[from(discovered_registry_entries_remain_live_journal_dependencies_provider_calls)] calls: Arc<
		AtomicUsize,
	>,
) -> upstream_fixtures::RouterFuture {
	async move {



	let server=reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let calls=calls.clone(); let body = request.json::<Value>().unwrap(); async move {
        let message=if calls.fetch_add(1,Ordering::SeqCst)==0 {
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"discover","type":"function","function":{"name":"agent_discover","arguments":"{\"capability\":\"journal.discovery\"}"}}]})
        } else {
            // The tool result hands the model a card per Agent, not the whole definition (#769).
            let result = discovery_result(&body).expect("the discovery result");
            let agents = result["agents"].as_array().unwrap();
            assert!(!agents.is_empty(), "{result}");
            for agent in agents {
                let mut fields: Vec<_> = agent["entity"].as_object().unwrap().keys().cloned().collect();
                fields.sort();
                assert_eq!(
                    fields,
                    ["capabilities","description","id","kind","languages","model","name","tags","version"],
                    "{agent}"
                );
            }
            assert!(result.to_string().contains("discovered-private-metadata"));
            assert!(result["errors"].is_array(), "{result}");
            json!({"role":"assistant","content":"Completed discovery"})
        };
        let reason=if message.get("tool_calls").is_some(){"tool_calls"}else{"stop"};
        reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":reason,"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
    }})).into_server_router();



Arc::new(server)}.boxed().shared()
}

struct DiscoveredRegistryEntriesRemainLiveJournalDependenciesProvider {
	application: common::ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	calls: Arc<AtomicUsize>,
}

#[rstest::fixture]
fn discovered_registry_entries_remain_live_journal_dependencies_provider(
	#[from(discovered_registry_entries_remain_live_journal_dependencies_provider_calls)] calls: Arc<
		AtomicUsize,
	>,
	#[from(common::runtime)] _runtime: common::RuntimeFuture,
	#[from(discovered_registry_entries_remain_live_journal_dependencies_provider_router)]
	#[with(calls.clone())]
	_router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	_server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(),aidash_server::sse::Service::new(Default::default()),Arc::new(|r|r),_runtime.clone())]
	_application: common::ApplicationFuture,
) -> BoxFuture<'static, DiscoveredRegistryEntriesRemainLiveJournalDependenciesProvider> {
	async move {
		DiscoveredRegistryEntriesRemainLiveJournalDependenciesProvider {
			application: _application.await,
			server: _server.await,
			calls,
		}
	}
	.boxed()
}
