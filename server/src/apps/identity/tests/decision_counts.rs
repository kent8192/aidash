//! How many `registry.read` decisions a read walk and a worker boundary write (#404, #769).
//!
//! The counts are the same on the commit before #769: a definition is decided once per
//! transaction however many Runs of a walk name it.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::harness::Harness;
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use common::native_application as fixture;
use reinhardt::query::ExprTrait as _;
use serde_json::{Value, json};
use uuid::Uuid;

/// The `registry.read` decisions written so far, one count per resource.
async fn registry_reads(f: &aidash_server::federation::Federation) -> Vec<(String, i64)> {
	sqlx::query_as(
		"SELECT resource_id, COUNT(*) FROM authorization_decisions \
		 WHERE action = 'registry.read' GROUP BY resource_id ORDER BY resource_id",
	)
	.fetch_all(f.store.pool.fixture_driver())
	.await
	.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn thread_live_runs_continue_to_an_older_paused_run(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, task) =
		common::bootstrap_unassigned(&f, &app, "http://127.0.0.1:9", false, false).await;
	let thread: Uuid = sqlx::query_scalar("SELECT thread_id FROM tasks WHERE id = $1")
		.bind(task)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, body) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let old: Uuid = sqlx::query_scalar("SELECT id FROM task_executions WHERE task_id = $1")
		.bind(task)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(old)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("control"), "PAUSED")
				.value_expr(
					reinhardt::query::Alias::new("control_source"),
					reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN 'system' ELSE control_source END"),
				)
				.value_expr(
					reinhardt::query::Alias::new("control_revision"),
					reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
				)
				.value_expr(
					reinhardt::query::Alias::new("updated_at"),
					reinhardt::query::Expr::cust("now() - interval '30 days'"),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(old)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	for _ in 0..50 {
		let (status, task) = common::request(
			&app,
			&token,
			"POST",
			&format!("/api/threads/{thread}/tasks"),
			json!({"title":"New task", "description":"New run","parent_id":task}),
		)
		.await;
		assert_eq!(status, 200, "{task}");
		let (status, run) = common::request(
			&app,
			&token,
			"POST",
			&format!("/api/tasks/{}/claim", task["id"].as_str().unwrap()),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
		)
		.await;
		assert_eq!(status, 200, "{run}");
	}
	let (status, first) = common::request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{thread}/executions?live=true"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{first}");
	assert_eq!(first["items"].as_array().unwrap().len(), 50);
	let cursor = first["next_cursor"].as_str().unwrap();
	let (status, second) = common::request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{thread}/executions?live=true&cursor={cursor}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{second}");
	assert!(
		second["items"]
			.as_array()
			.unwrap()
			.iter()
			.any(|run| run["id"] == old.to_string() && run["control"] == "PAUSED")
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_walk_over_two_runs_with_one_binding_decides_each_definition_once(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, first) =
		common::bootstrap_unassigned(&f, &app, "http://127.0.0.1:9", false, false).await;
	// A second Task of the same Thread, claimed by the same Agent, so both Runs name one Binding.
	let run = |task: Uuid| {
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}).to_string()
			+ &task.to_string()
	};
	let _ = run;
	let thread: Uuid = sqlx::query_scalar("SELECT thread_id FROM tasks WHERE id = $1")
		.bind(first)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, second) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{thread}/tasks"),
		json!({"title":"Second","description":"Same Binding","parent_id":first}),
	)
	.await;
	assert_eq!(status, 200, "{second}");
	let second: Uuid = second["id"].as_str().unwrap().parse().unwrap();
	for task in [first, second] {
		let (status, body) = common::request(
			&app,
			&token,
			"POST",
			&format!("/api/tasks/{task}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	let runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert_eq!(runs.len(), 2);
	let (read, reader) = (runs[0].id, runs[1].id);
	// The second Run read the first, so reading the second walks both. The product records the
	// delivery with the read; an undelivered read hides the Run's work (ADR 0221).
	for statement in [
		"INSERT INTO authorization_run_inputs (run_id, tenant, thread_id, resource_kind, resource_id, walk, created_at) \
		 VALUES ($1, 'acme', $2, 'run', $3, 'producer', now())",
		"INSERT INTO authorization_run_reads (run_id, tenant, thread_id, resource_kind, resource_id) \
		 VALUES ($1, 'acme', $2, 'run', $3)",
	] {
		sqlx::query(statement)
			.bind(reader)
			.bind(thread)
			.bind(read)
			.execute(f.store.pool.fixture_driver())
			.await
			.unwrap();
	}

	let before = registry_reads(&f).await;
	let (status, body) = common::request(
		&app,
		&token,
		"GET",
		&format!("/api/executions/{reader}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let after = registry_reads(&f).await;
	let written: Vec<(String, i64)> = after
		.iter()
		.map(|(id, count)| {
			let earlier = before
				.iter()
				.find(|(other, _)| other == id)
				.map_or(0, |(_, count)| *count);
			(id.clone(), count - earlier)
		})
		.filter(|(_, count)| *count > 0)
		.collect();
	assert!(!written.is_empty(), "the walk decided nothing");
	assert!(
		written.iter().all(|(_, count)| *count == 1),
		"each definition is decided once across both Runs: {written:?}"
	);
	println!(
		"WALK_DEFINITIONS={} WALK_DECISIONS={}",
		written.len(),
		written.iter().map(|(_, c)| c).sum::<i64>()
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn one_worker_boundary_writes_the_registry_read_rows_it_wrote_before(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, task) =
		common::bootstrap_unassigned(&f, &app, "http://127.0.0.1:9", false, false).await;
	let (status, body) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let before = registry_reads(&f).await;
	let _ = Harness {
		federation: f.clone(),
	}
	.worker_once()
	.await;
	let after = registry_reads(&f).await;
	let written: Vec<(String, i64)> = after
		.iter()
		.map(|(id, count)| {
			let earlier = before
				.iter()
				.find(|(other, _)| other == id)
				.map_or(0, |(_, count)| *count);
			(id.clone(), count - earlier)
		})
		.filter(|(_, count)| *count > 0)
		.collect();
	let total: i64 = written.iter().map(|(_, count)| count).sum();
	println!("BOUNDARY_DECISIONS={total} PER_RESOURCE={written:?}");
	// 48 on the commit before #769 (46 after: the Decider is decided once, not twice).
	// 54 with the Schedule tools (#557): 46 plus four default tools, two rows each.
	// 56 with Node Drives (#1019): drive_search and deliverable_note replace the
	// artifact tool, one more default tool.
	// 58 with drive_copy (#1176), one more default tool.
	// 60 with task_outcome (#1190), the required outcome declaration.
	// 84 with the twelve built-in Skills (#1355): each seeded Skill adds one
	// resource read twice per boundary, like every other definition.
	assert!(
		total <= 84,
		"a boundary writes no more than before: {total} {written:?}"
	);
	assert!(total > 0, "the boundary decided nothing");
	common::cleanup(f, &url, &schema).await;
}

/// A larger Tenant must not increase the decision cost of a dashboard read.
#[rstest::rstest]
#[tokio::test]
async fn state_decisions_stay_bounded_when_threads_and_runs_double(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, first_task) =
		common::bootstrap_unassigned(&f, &app, "http://127.0.0.1:9", false, false).await;

	let (status, first_run) = common::request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{first_task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{first_run}");

	let run_id: Uuid = sqlx::query_scalar("SELECT id FROM task_executions WHERE task_id = $1")
		.bind(first_task)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let thread: Uuid = sqlx::query_scalar("SELECT thread_id FROM tasks WHERE id = $1")
		.bind(first_task)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let request_id = Uuid::new_v4();
	sqlx::query("INSERT INTO human_requests (id, tenant, thread_id, run_id, kind, prompt, request_key, created_at) VALUES ($1, 'acme', $2, $3, 'QUESTION', 'Still waiting?', 'old-request', now() - interval '30 days')")
        .bind(request_id).bind(thread).bind(run_id).execute(f.store.pool.fixture_driver()).await.unwrap();
	let deadline = chrono::Utc::now() + chrono::Duration::days(2);
	let waiting = aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Human {
		request_id,
		answer_by: Some(deadline),
		resume: aidash_domain::ResumeState::Ready(aidash_domain::ReadyState {}),
	}));
	let pending = aidash_domain::run_state::encode(&waiting, &Default::default()).unwrap();
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run_id)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("phase"), "WAITING")
				.value(reinhardt::query::Alias::new("pending"), pending)
				.value_expr(
					reinhardt::query::Alias::new("created_at"),
					reinhardt::query::Expr::cust("now() - interval '30 days'"),
				)
				.value_expr(
					reinhardt::query::Alias::new("updated_at"),
					reinhardt::query::Expr::cust("now() - interval '30 days'"),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run_id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let count = || async {
		sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM authorization_decisions")
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	let mut measurements = Vec::new();
	let mut decision_breakdowns = Vec::new();
	for batch in [59, 60] {
		for _ in 0..batch {
			let (status, thread) = common::request(
				&app,
				&token,
				"POST",
				"/api/threads",
				json!({"title":"Window","request":"Create a run","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
			)
			.await;
			assert_eq!(status, 200, "{thread}");
			let task = &thread["task"];
			let thread = thread["id"].as_str().unwrap();
			if !measurements.is_empty() {
				// Add older history while keeping the current windows identical.
				let thread_id = Uuid::parse_str(thread).unwrap();
				let mut tx = f
					.store
					.pool
					.begin(&aidash_application::tenancy::TEST_FIXTURE)
					.await
					.unwrap();
				aidash_server::database::lock_order::execute_update_for_mode(
					tx.as_mut(),
					aidash_server::database::lock_order::LockResource::Threads,
					vec![aidash_server::database::lock_order::LockKey::Uuid(
						thread_id,
					)],
					aidash_server::database::lock_order::LockMode::Update,
					true,
					|update| {
						update
							.value_expr(
								reinhardt::query::Alias::new("created_at"),
								reinhardt::query::Expr::cust("created_at - interval '1 year'"),
							)
							.and_where(
								reinhardt::query::Expr::col("id")
									.eq(reinhardt::query::Expr::value(thread_id)),
							);
					},
				)
				.await
				.unwrap();
				tx.commit().await.unwrap();
			}
			let (status, run) = common::request(
				&app,
				&token,
				"POST",
				&format!("/api/tasks/{}/claim", task["id"].as_str().unwrap()),
				json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
			)
			.await;
			assert_eq!(status, 200, "{run}");
		}
		// Align the Task, Run, and Conversation windows with the Thread window,
		// so both measurements reference the same set of recent Threads.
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
					.value_expr(
						reinhardt::query::Alias::new("created_at"),
						reinhardt::query::Expr::cust(
							"(SELECT created_at FROM threads WHERE threads.id = tasks.thread_id)",
						),
					)
					.and_where(
						reinhardt::query::Expr::col("tenant")
							.eq(reinhardt::query::Expr::value("acme")),
					);
			},
		)
		.await
		.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::All],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value_expr(
						reinhardt::query::Alias::new("updated_at"),
						reinhardt::query::Expr::cust(
							"(SELECT created_at FROM tasks WHERE tasks.id = task_executions.task_id)",
						),
					)
					.and_where(
						reinhardt::query::Expr::col("tenant")
							.eq(reinhardt::query::Expr::value("acme")),
					)
					.and_where(
						reinhardt::query::Expr::col("id").ne(reinhardt::query::Expr::value(run_id)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		sqlx::query("UPDATE conversations SET created_at = threads.created_at FROM threads WHERE conversations.thread_id = threads.id AND conversations.tenant = threads.tenant AND conversations.tenant = 'acme'")
			.execute(f.store.pool.fixture_driver()).await.unwrap();
		// Hold the independent event projection constant while changing the sizes
		// of the Thread and Run collections.
		sqlx::query("DELETE FROM events WHERE tenant = 'acme'")
			.execute(f.store.pool.fixture_driver())
			.await
			.unwrap();
		// Registry admission has its own caches and is outside this change. Warm
		// them for both measurements so the first read is not a cold start.
		let (status, warm) = common::request(&app, &token, "GET", "/api/state", Value::Null).await;
		assert_eq!(status, 200, "{warm}");
		let before = count().await;
		let sequence: i64 =
			sqlx::query_scalar("SELECT COALESCE(MAX(sequence), 0) FROM authorization_decisions")
				.fetch_one(f.store.pool.fixture_driver())
				.await
				.unwrap();
		let (status, state) = common::request(&app, &token, "GET", "/api/state", Value::Null).await;
		assert_eq!(status, 200, "{state}");

		assert!(
			state["human_requests"]
				.as_array()
				.unwrap()
				.iter()
				.any(|row| row["id"] == request_id.to_string()),
			"old pending request missing: {state}"
		);
		let old_request = state["human_requests"]
			.as_array()
			.unwrap()
			.iter()
			.find(|row| row["id"] == request_id.to_string())
			.unwrap();
		assert_eq!(
			old_request["answer_by"]
				.as_str()
				.unwrap()
				.parse::<chrono::DateTime<chrono::Utc>>()
				.unwrap(),
			deadline
		);
		assert!(
			!state["runs"]
				.as_array()
				.unwrap()
				.iter()
				.any(|row| row["id"] == run_id.to_string()),
			"old run is still inside the window"
		);
		let after = count().await;
		decision_breakdowns.push(sqlx::query_as::<_, (String, i64)>("SELECT action, COUNT(*) FROM authorization_decisions WHERE sequence > $1 GROUP BY action ORDER BY action")
			.bind(sequence).fetch_all(f.store.pool.fixture_driver()).await.unwrap());
		assert!(state["next_cursors"]["threads"].is_string());
		assert!(state["next_cursors"]["runs"].is_string());
		measurements.push(after - before);
		let cursor = state["next_cursors"]["threads"].as_str().unwrap();
		let node = state["threads"][0]["node"].as_str().unwrap();
		let (status, page) = common::request(
			&app,
			&token,
			"GET",
			&format!("/api/threads?node={node}&cursor={cursor}"),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{page}");
		let threads = page["items"].as_array().unwrap();
		assert!(!threads.is_empty());
		assert!(threads.len() <= 50);
		assert!(
			threads
				.iter()
				.all(|row| row["node"] == node && row["id"] != cursor)
		);
		assert_eq!(page["next_cursor"].is_string(), threads.len() == 50);
	}
	assert_eq!(
		measurements[0], measurements[1],
		"decision counts: {measurements:?}; by action: {decision_breakdowns:?}"
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn state_node_scope_empty_cursors_and_administrator_collections(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, _) = common::bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let (status, state) = common::request(&app, &token, "GET", "/api/state", Value::Null).await;
	assert_eq!(status, 200, "{state}");
	let thread = &state["threads"][0];
	let node = thread["node"].as_str().unwrap();
	assert!(state["next_cursors"]["threads"].is_null());
	let (status, scoped) = common::request(
		&app,
		&token,
		"GET",
		&format!("/api/state?node={node}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{scoped}");
	assert!(
		scoped["threads"]
			.as_array()
			.unwrap()
			.iter()
			.all(|row| row["node"] == node)
	);
	assert!(
		scoped["events"]
			.as_array()
			.unwrap()
			.iter()
			.all(|row| row["node"].is_null() || row["node"] == node)
	);
	assert!(
		scoped["threads"]
			.as_array()
			.unwrap()
			.iter()
			.any(|row| row["id"] == thread["id"])
	);
	let (status, absent) = common::request(
		&app,
		&token,
		"GET",
		"/api/state?node=missing-node",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{absent}");
	for field in [
		"threads",
		"tasks",
		"runs",
		"human_requests",
		"conversations",
	] {
		assert!(
			absent[field].as_array().unwrap().is_empty(),
			"{field}: {absent}"
		);
		assert!(absent["next_cursors"][field].is_null());
	}
	let (status, admin) = common::request(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"GET",
		"/api/state",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{admin}");
	for field in [
		"threads",
		"tasks",
		"runs",
		"human_requests",
		"conversations",
	] {
		assert!(admin[field].as_array().unwrap().is_empty());
		assert!(admin["next_cursors"][field].is_null());
	}
	common::cleanup(f, &url, &schema).await;
}
