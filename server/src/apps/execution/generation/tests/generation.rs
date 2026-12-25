#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use common::upstream_fixtures;
use futures_util::{FutureExt, future::BoxFuture};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Notify;

use upstream_fixtures::{async_upstream, reply};
#[path = "../../tests/support/fixtures.rs"]
mod common;
#[path = "../../tests/support/late_subnode.rs"]
mod late_subnode;
use common::*;

use serde_json::{Value, json};

async fn definition(app: &common::TestApplication, token: &str) -> Value {
	let (_, mut template) = request(
		app,
		token,
		"GET",
		"/api/registry/research/1.0.0",
		Value::Null,
	)
	.await;
	template["id"] = json!("research-template");
	template["capabilities"] = json!(["special.research"]);
	json!({"enabled":true,"template":template,"permissions":{"roles":[],"groups":[],"attributes":{"team":"research"}},"approval_required":true,"limits":{"max_agents":4,"max_concurrent":2,"max_depth":2,"lifetime_seconds":3600}})
}

/// Two recovery passes at once, each in a task of its own like two workers. One
/// task may not start provider work while it holds a transaction (ADR 0224).
async fn reconcile_twice(
	f: &aidash_server::federation::Federation,
) -> (aidash_server::Result<usize>, aidash_server::Result<usize>) {
	let pass = || {
		let f = f.clone();
		tokio::spawn(async move {
			test_root(async |outside| {
				aidash_server::generation::provision::reconcile(outside, &f).await
			})
			.await
		})
	};
	let (a, b) = tokio::join!(pass(), pass());
	(a.unwrap(), b.unwrap())
}

#[rstest::rstest]
#[tokio::test]
async fn generation_policy_is_revisioned_and_requests_reserve_deduplicated_quota(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let spec = definition(&app, &token).await;
	let (status, created) = request(
		&app,
		&token,
		"POST",
		"/api/generation/acme/policies/research",
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{created}");
	assert_eq!(created["revision"], 1);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		409
	);
	let (_, thread) = request(
		&app,
		&token,
		"POST",
		"/api/threads",
		json!({"title":"Missing agent","request":"Find an approved specialist","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
	)
	.await;
	let (_,task)=request(&app,&token,"POST",&format!("/api/threads/{}/tasks",thread["id"].as_str().unwrap()),json!({"title":"Specialist","description":"Find an approved specialist","requirements":{"capability":"special.research"},"parent_id":thread["task"]["id"]})).await;
	let path = format!(
		"/api/generation/acme/tasks/{}/assign",
		task["id"].as_str().unwrap()
	);
	let body = json!({"policy_id":"research","reason":"no approved specialist"});
	let (status, assignment) = request(&app, &token, "POST", &path, body.clone()).await;
	assert_eq!(status, 200, "{assignment}");
	assert_eq!(assignment["kind"], "generated");
	let generated = &assignment["generation"];
	assert_eq!(generated["status"], "PENDING_APPROVAL");
	assert_eq!(generated["definition"]["config"]["model"]["id"], "model");
	let changed = request(
		&app,
		&token,
		"POST",
		&path,
		json!({"policy_id":"research","reason":"different request for this task"}),
	)
	.await;
	assert_eq!(changed.0, 409, "{changed:?}");
	assert!(
		changed
			.1
			.to_string()
			.contains("different generation request"),
		"{changed:?}"
	);
	let repeated = request(&app, &token, "POST", &path, body).await;
	assert_eq!(repeated, (200, assignment));
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert_eq!(policies[0]["generated_count"], 1);
	assert!(policies[0].get("allocated_tokens").is_none());
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty(),
		"approval must precede activation"
	);
	// Concurrent administrators serialize before reading the expected revision;
	// neither may deadlock while upgrading a shared policy lease.
	{
		let mut policy_lock = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap())
			.await
			.unwrap();
		let pid: i32 = aidash_server::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("pg_backend_pid()"))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *policy_lock)
		.await
		.unwrap();
		let _: String = aidash_server::database::lock_order::scalar_one(
			&mut *policy_lock,
			aidash_server::database::lock_order::LockResource::AuthorizationBundles,
			vec![aidash_server::database::lock_order::LockKey::Text(
				"acme".into(),
			)],
			aidash_server::database::lock_order::LockMode::Share,
			None,
			Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("authorization_bundles"))
				.and_where(Expr::col("tenant").eq(Expr::value("acme")))
				.to_owned(),
		)
		.await
		.unwrap();
		let update = || {
			request(
				&app,
				&token,
				"POST",
				"/api/generation/acme/policies/research",
				json!({"expected_revision":1,"spec":spec}),
			)
		};
		let updates = futures_util::future::join(update(), update());
		tokio::pin!(updates);
		tokio::select! {
			result = &mut updates => panic!("policy writers did not wait for the held lease: {result:?}"),
			() = common::wait_for_blocked(&f.store.pool, pid, 2) => {},
		}
		policy_lock.rollback().await.unwrap();
		let (first, second) = updates.await;
		let mut statuses = [first.0, second.0];
		statuses.sort();
		assert_eq!(statuses, [200, 409], "{first:?} {second:?}");
	}
	cleanup(f, &url, &schema).await;
}

async fn missing_task(app: &common::TestApplication, token: &str) -> String {
	let node = aidash_domain::nodes::NodeName::derived("acme");
	missing_task_on_node(app, token, &node).await
}

async fn missing_task_on_node(
	app: &common::TestApplication,
	token: &str,
	node: &aidash_domain::nodes::NodeName,
) -> String {
	let (status, ws) = request(
		app,
		token,
		"POST",
		"/api/threads",
		json!({"title":"Generated work","request":"Find an approved specialist","target_kind":"node","target":{"id":node,"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{ws}");
	let (status, task) = request(app, token, "POST", &format!("/api/threads/{}/tasks", ws["id"].as_str().unwrap()), json!({"title":"Specialist","description":"Find an approved specialist","requirements":{"capability":"special.research"},"parent_id":ws["task"]["id"]})).await;
	assert_eq!(status, 200, "{task}");
	task["id"].as_str().unwrap().to_owned()
}

#[rstest::rstest]
#[tokio::test]
async fn approval_activation_and_stop_are_atomic_and_audited(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let spec = definition(&app, &token).await;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	let (_, assignment) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"research","reason":"missing specialist"}),
	)
	.await;
	let job = &assignment["generation"];
	let path = format!(
		"/api/generation/acme/requests/{}/control",
		job["id"].as_str().unwrap()
	);
	let (status, approved) = request(
		&app,
		&token,
		"POST",
		&path,
		json!({"action":"approve","reason":"reviewed definition"}),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	assert_eq!(approved["status"], "QUEUED");
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert_eq!(runs.len(), 1);
	assert_eq!(runs[0].agent_id, job["agent_id"].as_str().unwrap());
	let (status, replayed) = request(
		&app,
		&token,
		"POST",
		&path,
		json!({"action":"approve","reason":"reviewed definition"}),
	)
	.await;
	assert_eq!(status, 200);
	assert_eq!(replayed["status"], "ACTIVE");
	let grant: Vec<String> = {
		let query_bind_1 = runs[0].id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("subject_chain")),
				))
				.from(reinhardt::query::Alias::new("authorization_execution"))
				.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
					"(run_id = ?)".to_owned(),
					vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(grant.len(), 2);
	assert_eq!(grant[0], "alice");
	let (status, stopped) = request(
		&app,
		&token,
		"POST",
		&path,
		json!({"action":"stop","reason":"no longer needed"}),
	)
	.await;
	assert_eq!(status, 200, "{stopped}");
	assert_eq!(stopped["status"], "STOPPED");

	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&path,
			json!({"action":"stop","reason":"no longer needed"})
		)
		.await,
		(200, stopped)
	);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&path,
			json!({"action":"approve","reason":"reopen"})
		)
		.await
		.0,
		409
	);
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert!(policies[0].get("allocated_tokens").is_none());
	assert_eq!(policies[0]["generated_count"], 1);
	let (status, history) = request(
		&app,
		&token,
		"GET",
		&path.replace("/control", "/history"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{history}");
	assert_eq!(history.as_array().unwrap().len(), 4);
	assert_eq!(history[0]["status"], "PENDING_APPROVAL");
	assert_eq!(history[1]["status"], "QUEUED");
	assert_eq!(history[1]["actor"], "alice");
	assert_eq!(history[1]["reason"], "reviewed definition");
	assert_eq!(history[2]["status"], "ACTIVE");
	assert_eq!(history[3]["status"], "STOPPED");
	assert_eq!(history[3]["actor"], "alice");
	assert_eq!(history[3]["reason"], "no longer needed");
	let subject = aidash_server::domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
		job["agent_id"].as_str().unwrap(),
		"1.0.0",
	);
	let snapshot = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.store.pool.clone(),
		}
		.snapshot(outside, "acme")
		.await
	})
	.await
	.unwrap();
	assert!(!snapshot.bundle.subjects[&subject].enabled);
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	worker.worker_once().await.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, runs[0].id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"CANCELLED"
	);
	cleanup(f, &url, &schema).await;
}

async fn index_drive_path(store: &aidash_server::store::Store, path: &str) {
	use aidash_server::apps::drives::models::{
		DriveEntriesRow, DriveIndexRequestsRow, DriveVersionsRow, DrivesRow,
	};
	use reinhardt::db::orm::{Model, execution::convert_values};

	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let mut drive = DrivesRow::objects()
		.filter(DrivesRow::field_tenant().eq("acme"))
		.all_with_executor(tx.as_mut())
		.await
		.unwrap()
		.pop()
		.unwrap();
	drive.head = 1;
	DrivesRow::objects()
		.save_with_executor(tx.as_mut(), &drive)
		.await
		.unwrap();
	let digest = "a".repeat(64);
	let (sql, values) = Query::insert()
		.into_table(Alias::new("core_blobs"))
		.columns(["tenant", "digest", "size", "storage_generation"].map(Alias::new))
		.values_panic([
			Expr::value("acme"),
			Expr::value(&digest),
			Expr::value(1_i64),
			Expr::value(1_i64),
		])
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await.unwrap();
	let version = DriveVersionsRow::build()
		.tenant("acme")
		.drive(drive.id)
		.version(drive.head)
		.author("alice")
		.created_at(chrono::Utc::now())
		.change_count(1)
		.task_id(None)
		.run_id(None)
		.operation_id(None)
		.finish();
	DriveVersionsRow::objects()
		.insert_with_executor(tx.as_mut(), &version)
		.await
		.unwrap();
	let entry = DriveEntriesRow::build()
		.tenant("acme")
		.drive(drive.id)
		.path(path)
		.digest(digest)
		.size(1)
		.media_type("text/plain")
		.added_in_version(drive.head)
		.removed_in_version(None)
		.indexed(true)
		.owner_departed_at(None)
		.finish();
	DriveEntriesRow::objects()
		.insert_with_executor(tx.as_mut(), &entry)
		.await
		.unwrap();
	let request = DriveIndexRequestsRow::build()
		.tenant("acme")
		.drive(drive.id)
		.version(drive.head)
		.requester("alice")
		.estimated_micros(None)
		.state("ready")
		.attempts(0)
		.retry_at(None)
		.finish();
	DriveIndexRequestsRow::objects()
		.insert_with_executor(tx.as_mut(), &request)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn unpinned_drive_search_returns_paths_twice_without_spending_the_embedding_budget(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	assert!(f.store.provider_credentials.is_none());
	let model = MockServiceWorker::new();
	for id in ["search-1", "search-2"] {
		let call = json!({
			"id":id, "type":"function",
			"function":{"name":"drive_search","arguments":json!({"query":"ledger"}).to_string()}
		});
		let response = json!({
			"choices":[{"index":0,"finish_reason":"tool_calls",
				"message":{"role":"assistant","content":null,"tool_calls":[call]}}],
			"usage":{"prompt_tokens":1,"completion_tokens":1}
		});
		model.handle(
			rest::post("/v1/chat/completions")
				.once()
				.respond(MockResponse::json(response)),
		);
	}
	model.handle(
		rest::post("/v1/chat/completions").respond(MockResponse::json(json!({
			"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Done"}}],
			"usage":{"prompt_tokens":1,"completion_tokens":1}
		}))),
	);
	model.start().await;
	let (_, token) = bootstrap_subject(&f, &app, &model.url()).await;
	let path = "accounts/Ledger.txt";
	index_drive_path(&f.store, path).await;
	let provider = aidash_application::embedding::default_embedding();
	let (status, approval) = post(
		&app,
		&token,
		"/api/authorization/acme/catalog",
		json!({
			"node":aidash_domain::nodes::NodeName::derived("acme"), "entry":provider,
			"expected_revision":0, "enabled":true
		}),
	)
	.await;
	assert_eq!(status, 200, "{approval}");
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	spec["embedding"] = json!({"provider":provider,"calls_per_agent":1,"call_budget":1});
	let (status, policy) = post(
		&app,
		&token,
		"/api/generation/acme/policies/research",
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{policy}");
	let task = missing_task(&app, &token).await;
	let (status, assignment) = post(
		&app,
		&token,
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"research","reason":"specialist missing"}),
	)
	.await;
	assert_eq!(status, 200, "{assignment}");
	assert_eq!(assignment["kind"], "generated");
	let request = assignment["generation"]["id"].as_str().unwrap();
	let usage_path = format!("/api/generation/acme/requests/{request}/usage");
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let (status, before) = get(&app, &token, &usage_path).await;
	assert_eq!(status, 200, "{before}");
	assert_eq!(before["embedding_call_limit"], 1);
	assert_eq!(before["embedding_calls"], 0);

	let worker = aidash_server::harness::Harness {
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
	let results = run
		.context
		.events()
		.filter_map(|event| match event {
			aidash_domain::context::ContextEvent::Tool { call, result, .. }
				if call.name == "drive_search" =>
			{
				Some(common::tool_receipt(result))
			}
			_ => None,
		})
		.collect::<Vec<_>>();
	let (status, after) = get(&app, &token, &usage_path).await;
	assert_eq!(status, 200, "{after}");
	assert_eq!(
		after["embedding_calls"], before["embedding_calls"],
		"{results:?}"
	);
	assert_eq!(results.len(), 2, "{results:?} {:?}", run.causes);
	for result in results {
		assert_eq!(
			result["semantic"],
			json!({"state":"unavailable","reason":"embedding_provider_unbound"}),
			"{result}"
		);
		assert_eq!(result["matches"].as_array().unwrap().len(), 1);
		assert_eq!(result["matches"][0]["path"], path);
	}
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn generated_agent_completes_with_pinned_definition_and_refunds_unused_allowance(
	#[future(awt)]
	#[from(provider_1)]
	fixture: Provider1Fixture,
) {
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();

	let (_, token) = bootstrap_subject(&f, &app, &endpoint).await;
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	let (status, assignment) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"research","reason":"specialist missing"}),
	)
	.await;
	assert_eq!(status, 200, "{assignment}");
	let job = &assignment["generation"];
	spec["template"]["config"]["instructions"] = json!("A later template revision");
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":1,"spec":spec})
		)
		.await
		.0,
		200
	);
	let (a, b) = reconcile_twice(&f).await;
	a.unwrap();
	b.unwrap();
	let runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert_eq!(runs.len(), 1);
	let entry = aidash_server::database::test_root(async |outside| {
		f.registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&runs[0].agent_id,
				&runs[0].agent_version,
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(entry.config["instructions"], "Test approved work");
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	for _ in 0..8 {
		worker.worker_once().await.unwrap();
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, runs[0].id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, task.parse().unwrap())
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"COMPLETED"
	);
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert!(policies[0].get("allocated_tokens").is_none());
	let (_, jobs) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	assert_eq!(jobs[0]["status"], "COMPLETED");
	assert_eq!(jobs[0]["policy_revision"], 1);
	let (status, pinned) = request(
		&app,
		&token,
		"GET",
		&format!(
			"/api/generation/acme/requests/{}/spec",
			job["id"].as_str().unwrap()
		),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200);
	assert_eq!(
		pinned["template"]["config"]["instructions"],
		"Test approved work"
	);
	assert_eq!(pinned["permissions"]["attributes"]["team"], "research");
	let (status, usage) = request(
		&app,
		&token,
		"GET",
		&format!(
			"/api/generation/acme/requests/{}/usage",
			job["id"].as_str().unwrap()
		),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200);
	assert_eq!(
		usage,
		json!({"used_tokens":140,"inference_attempts":1,"embedding_call_limit":0,"embedding_calls":0})
	);
	assert_eq!(jobs[0]["id"], job["id"]);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&format!(
				"/api/generation/acme/requests/{}/control",
				job["id"].as_str().unwrap()
			),
			json!({"action":"delete","reason":"finished"})
		)
		.await
		.0,
		200
	);
	drop(server);
	cleanup(f, &url, &schema).await;
}

/// A generated agent is reused in another chain of the person whose chain
/// generated it, refused to another person, and stays live while either chain
/// uses it (#1012 decision 49).
#[rstest::rstest]
#[tokio::test]
async fn a_generated_agent_serves_its_persons_chains_and_retires_when_none_uses_it(
	#[future(awt)]
	#[from(provider_1)]
	fixture: Provider1Fixture,
) {
	// Arrange: alice's request generated an agent for her first Task.
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();
	let (mut policy, token) = bootstrap_subject(&f, &app, &endpoint).await;
	policy["subjects"]["bob"] = json!({"kind":"user"});
	common::replace_policy(&f.store, "acme", policy).await;
	let bob = common::subject_credential(&f.store, "acme", "bob").await;
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	spec["limits"]["lifetime_seconds"] = Value::Null;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let first = missing_task(&app, &token).await;
	let (status, generated) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{first}/assign"),
		json!({"policy_id":"research","reason":"specialist missing"}),
	)
	.await;
	assert_eq!(status, 200, "{generated}");
	assert_eq!(generated["kind"], "generated");
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert_eq!(runs.len(), 1);
	let agent = json!({"id": runs[0].agent_id, "version": runs[0].agent_version});
	// Act: alice's second Task finds the generated agent; bob's may not use it.
	let second = missing_task(&app, &token).await;
	let (status, reused) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{second}/assign"),
		json!({"policy_id":"research","reason":"same specialist"}),
	)
	.await;
	let bobs = missing_task(&app, &bob).await;
	let (bob_status, refused) = request(
		&app,
		&bob,
		"POST",
		&format!("/api/tasks/{bobs}/delegate"),
		json!({"node_id": f.config.deployment, "agent": agent}),
	)
	.await;
	// Assert: no second generation request; bob's delegation is refused.
	assert_eq!(status, 200, "{reused}");
	assert_eq!(reused["kind"], "existing", "{reused}");
	assert_eq!(reused["delegation"]["agent_id"], agent["id"]);
	let (_, jobs) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	assert_eq!(jobs.as_array().unwrap().len(), 1, "{jobs}");
	assert_ne!(bob_status, 200, "{refused}");
	let runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert_eq!(runs.len(), 2);
	// The Run it was generated for ends: the other chain still uses it.
	let original = runs
		.iter()
		.find(|run| run.task_id.to_string() == first)
		.unwrap()
		.id;
	let other = runs
		.iter()
		.find(|run| run.task_id.to_string() == second)
		.unwrap()
		.id;
	let subnode = late_subnode::seed_subnode(&f, original, &[]).await;
	let subnode_query = Query::select()
		.columns(["state", "ended_reason"].map(Alias::new))
		.from(Alias::new("subnodes"))
		.and_where(Expr::col("id").eq(Expr::value(subnode)))
		.to_string(PostgresQueryBuilder);
	let subnode_state = || {
		sqlx::query_as::<_, (String, Option<String>)>(&subnode_query)
			.fetch_one(f.store.pool.fixture_driver())
	};
	let complete = |run: uuid::Uuid| {
		let store_pool = f.store.pool.clone();
		async move {
			let mut tx = store_pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
			aidash_server::database::native::query(
				&Query::delete()
					.from_table(Alias::new("run_leases"))
					.and_where(Expr::col("run_id").eq(Expr::value(run)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await
			.unwrap();
			aidash_server::database::lock_order::execute_update_for_mode(
				&mut *tx,
				aidash_server::database::lock_order::LockResource::TaskExecutions,
				vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
				aidash_server::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value("phase", "COMPLETED")
						.value_expr(Alias::new("lease_owner"), Expr::null())
						.and_where(Expr::col("id").eq(Expr::value(run)));
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
	};
	complete(original).await;
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let (_, jobs) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	assert_eq!(jobs[0]["status"], "ACTIVE", "{jobs}");
	assert_eq!(subnode_state().await.unwrap(), ("active".into(), None));
	// The reused Run makes its model calls under the generated agent and
	// finishes its own Task.
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	for _ in 0..12 {
		if aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, other).await
		})
		.await
		.unwrap()
		.phase()
		.as_str() == "COMPLETED"
		{
			break;
		}
		worker.worker_once().await.unwrap();
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, other)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, second.parse().unwrap())
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"COMPLETED"
	);
	// Interrupt reconciliation after retirement commits while the creating Run
	// is still locked. A subsequent pass must find and finish the cleanup.
	let mut locked_run = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::query_one(
		&mut *locked_run,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(original)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(original)))
			.to_owned(),
	)
	.await
	.unwrap();
	let runtime = f.clone();
	let sweep = tokio::spawn(async move {
		test_root(async |outside| {
			aidash_server::generation::provision::reconcile(outside, &runtime).await
		})
		.await
	});
	let request_id: uuid::Uuid =
		serde_json::from_value(generated["generation"]["id"].clone()).unwrap();
	let committed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		loop {
			let status: String =
				sqlx::query_scalar("SELECT status FROM generation_requests WHERE id = $1")
					.bind(request_id)
					.fetch_one(f.store.pool.fixture_driver())
					.await
					.unwrap();
			if status == "COMPLETED" {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
	})
	.await;
	sweep.abort();
	assert!(sweep.await.unwrap_err().is_cancelled());
	locked_run.rollback().await.unwrap();
	committed.expect("retirement must commit before cleanup acquires the creator lock");
	assert_eq!(subnode_state().await.unwrap(), ("active".into(), None));
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let (_, jobs) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	assert_eq!(jobs[0]["status"], "COMPLETED", "{jobs}");
	assert_eq!(
		subnode_state().await.unwrap(),
		("dissolved".into(), Some("creator_agent_removed".into()))
	);
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_requests_obey_quota_and_denial_releases_it_once(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let mut spec = definition(&app, &token).await;
	spec["limits"]["max_concurrent"] = json!(1);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let a = missing_task(&app, &token).await;
	let b = missing_task(&app, &token).await;
	let pa = format!("/api/generation/acme/tasks/{a}/assign");
	let pb = format!("/api/generation/acme/tasks/{b}/assign");
	let body = json!({"policy_id":"research","reason":"specialist missing"});
	let (ra, rb) = tokio::join!(
		request(&app, &token, "POST", &pa, body.clone()),
		request(&app, &token, "POST", &pb, body.clone())
	);
	let (accepted, retry) = match (ra.0, rb.0) {
		(200, 409) => (ra.1, pb),
		(409, 200) => (rb.1, pa),
		_ => panic!("{ra:?} {rb:?}"),
	};
	let control = format!(
		"/api/generation/acme/requests/{}/control",
		accepted["generation"]["id"].as_str().unwrap()
	);
	let denied = request(
		&app,
		&token,
		"POST",
		&control,
		json!({"action":"deny","reason":"unnecessary"}),
	)
	.await;
	assert_eq!(denied.0, 200, "{denied:?}");
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&control,
			json!({"action":"deny","reason":"unnecessary"})
		)
		.await,
		denied
	);

	let (status, history) = request(
		&app,
		&token,
		"GET",
		&control.replace("/control", "/history"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{history}");
	assert_eq!(history.as_array().unwrap().len(), 2);
	assert_eq!(history[0]["status"], "PENDING_APPROVAL");
	assert_eq!(history[1]["status"], "DENIED");
	assert_eq!(history[1]["actor"], "alice");
	assert_eq!(history[1]["reason"], "unnecessary");
	assert_eq!(request(&app, &token, "POST", &retry, body).await.0, 200);
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert_eq!(policies[0]["generated_count"], 2);
	assert!(policies[0].get("allocated_tokens").is_none());
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn agent_created_tasks_keep_generation_depth_when_requested_by_root(
	#[future(awt)]
	#[from(provider_2)]
	fixture: Provider2Fixture,
) {
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();

	let (_, token) = bootstrap_subject(&f, &app, &endpoint).await;
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	spec["limits"]["max_depth"] = json!(1);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&format!("/api/generation/acme/tasks/{task}/assign"),
			json!({"policy_id":"research","reason":"parent"})
		)
		.await
		.0,
		200
	);
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	for _ in 0..3 {
		worker.worker_once().await.unwrap();
	}
	let children: Vec<aidash_server::domain::Task> = {
		let query_bind_1 = task.parse::<uuid::Uuid>().unwrap();
		aidash_server::database::query_as(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk),
				))
				.from(reinhardt::query::Alias::new("tasks"))
				.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
					"(parent_id = ?)".to_owned(),
					vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_all(f.store.pool.in_scope(&TEST_FIXTURE))
		.await
	}
	.unwrap();
	assert_eq!(children.len(), 1);
	let origin: Vec<String> = {
		let query_bind_1 = children[0].id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("subject_chain")),
				))
				.from(reinhardt::query::Alias::new("authorization_task_origins"))
				.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
					"(task_id = ?)".to_owned(),
					vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(origin.len(), 2);
	// A live generated agent of the same person would take the child itself
	// (#1012 decision 49), so the parent's agent first reaches the end of its
	// lifetime: the child then needs a generation of its own, one level deeper.
	sqlx::query(
		"UPDATE generation_requests SET expires_at = CLOCK_TIMESTAMP() - INTERVAL '1 second' WHERE tenant = 'acme'",
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let (status, body) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{}/assign", children[0].id),
		json!({"policy_id":"research","reason":"nested"}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert!(body.to_string().contains("depth"));
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert_eq!(policies[0]["generated_count"], 1);
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn revoked_requester_cannot_activate_and_failed_admission_leaves_no_agent(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	let (_, assignment) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"research","reason":"request before revocation"}),
	)
	.await;
	sqlx::query(
		&reinhardt::query::Query::update()
			.table(reinhardt::query::Alias::new("authorization_credentials"))
			.value_expr(
				reinhardt::query::Alias::new("revoked_at"),
				reinhardt::query::Expr::cust("CURRENT_TIMESTAMP"),
			)
			.and_where(reinhardt::query::Expr::cust("subject = 'alice'"))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	// Every credential of Alice is revoked, so a new one reads the outcome.
	let reader = common::subject_credential(&f.store, "acme", "alice").await;
	let (_, jobs) = request(
		&app,
		&reader,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	assert_eq!(jobs[0]["status"], "FAILED");
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	assert!(
		aidash_server::database::test_root(async |outside| f
			.registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				assignment["generation"]["agent_id"].as_str().unwrap(),
				"1.0.0"
			)
			.await)
		.await
		.is_err()
	);
	let (_, policies) = request(
		&app,
		&reader,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert!(policies[0].get("allocated_tokens").is_none());
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn partial_usage_stays_unknown_and_only_the_next_complete_call_is_charged(
	#[future(awt)]
	#[from(provider_3)]
	fixture: Provider3Fixture,
) {
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();
	let calls = fixture.calls;
	let (_, token) = bootstrap_subject(&f, &app, &endpoint).await;
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	let (status, assignment) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"research","reason":"bounded work"}),
	)
	.await;
	assert_eq!(status, 200, "{assignment}");
	let request_id = assignment["generation"]["id"].as_str().unwrap();
	let usage_path = format!("/api/generation/acme/requests/{request_id}/usage");
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	// ADR 0169 removed token reservations. Partial usage is unknown and
	// does not prevent the model from finishing after the tool call.
	for _ in 0..12 {
		worker.worker_once().await.unwrap();
		let run = aidash_server::database::test_root(async |outside| {
			f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0);
		if run.phase().as_str() == "COMPLETED" {
			break;
		}
	}
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.phase().as_str(), "COMPLETED", "{:?}", run.causes);
	assert_eq!(calls.load(Ordering::SeqCst), 2);
	let reported: Vec<Option<i64>> = sqlx::query_scalar(
		&Query::select()
			.column("reported_tokens")
			.from("generation_usage")
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.order_by("created_at", reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(reported, [None, Some(12)]);
	let (status, usage) = get(&app, &token, &usage_path).await;
	assert_eq!(status, 200, "{usage}");
	assert_eq!(usage["inference_attempts"], 2);
	assert_eq!(usage["used_tokens"], 12);
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert!(policies[0].get("allocated_tokens").is_none());
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn worker_can_request_nested_generation_without_dropping_parent_authority(
	#[future(awt)]
	#[from(provider_4)]
	fixture: Provider4Fixture,
) {
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();

	let (_, token) = bootstrap_subject(&f, &app, &endpoint).await;
	let assignment_tool = json!({"id":"aidash.task_assign","version":"1.0.0"});
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	spec["template"]["binding_normalization"] = Value::Null;
	spec["template"]["config"]["bindings"].as_array_mut().unwrap().push(json!({
		"kind":"tool", "target":{"registry_deployment":f.config.deployment,"id":assignment_tool["id"],"version":assignment_tool["version"]}
	}));
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&format!("/api/generation/acme/tasks/{task}/assign"),
			json!({"policy_id":"research","reason":"parent"})
		)
		.await
		.0,
		200
	);
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	// A deadlock never ends, so the limit only needs to outlast slow runners:
	// one step sends about 2,000 statements, which took 5 to 10 s on a busy Mac.
	tokio::time::timeout(std::time::Duration::from_secs(120), async {
		for _ in 0..6 {
			worker.worker_once().await.unwrap();
		}
	})
	.await
	.expect("nested assignment must not deadlock its authority lease");
	let (_, jobs) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	// The worker's nested `task_assign` never gets its own generated agent
	// back (#1012 decision 49 reuses agents across a person's chains, not
	// inside the chain that asks), so it generates one level deeper.
	assert_eq!(jobs.as_array().unwrap().len(), 2, "{jobs}");
	let child = jobs
		.as_array()
		.unwrap()
		.iter()
		.find(|j| j["depth"] == 2)
		.unwrap();
	assert_eq!(child["status"], "QUEUED");
	assert_eq!(child["subject_chain"].as_array().unwrap().len(), 2);
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert_eq!(runs.len(), 2);
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn generation_reads_and_events_respect_denial_and_tenant_boundaries(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let spec = definition(&app, &token).await;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	let path = format!("/api/generation/acme/tasks/{task}/assign");
	let body = json!({"policy_id":"research","reason":"specialist"});
	let (_, assignment) = request(&app, &token, "POST", &path, body.clone()).await;
	let job = &assignment["generation"];
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"private-generation","effect":"deny","subjects":{"ids":["alice"]},"actions":["generation.read"],"resources":{"kinds":["generation","generation_policy"]}}));
	assert_eq!(
		request(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	assert_eq!(request(&app, &token, "POST", &path, body).await.0, 403);
	let (_, jobs) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	assert_eq!(jobs, json!([]));
	assert_eq!(
		request(
			&app,
			&token,
			"GET",
			&format!(
				"/api/generation/acme/requests/{}/spec",
				job["id"].as_str().unwrap()
			),
			Value::Null
		)
		.await
		.0,
		403
	);
	assert_eq!(
		request(
			&app,
			&token,
			"GET",
			&format!(
				"/api/generation/acme/requests/{}/usage",
				job["id"].as_str().unwrap()
			),
			Value::Null
		)
		.await
		.0,
		403
	);
	let (_, events) = request(&app, &token, "GET", "/api/events", Value::Null).await;
	assert!(
		events["events"]
			.as_array()
			.unwrap()
			.iter()
			.all(|e| !e["kind"].as_str().unwrap().starts_with("generation."))
	);
	assert_eq!(
		request(
			&app,
			&token,
			"GET",
			&format!(
				"/api/generation/acme/requests/{}/history",
				job["id"].as_str().unwrap()
			),
			Value::Null
		)
		.await
		.0,
		403
	);
	assert_eq!(
		request(
			&app,
			&token,
			"GET",
			"/api/generation/other/requests",
			Value::Null
		)
		.await
		.0,
		403
	);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&format!(
				"/api/generation/other/requests/{}/control",
				job["id"].as_str().unwrap()
			),
			json!({"action":"approve","reason":"cross tenant"})
		)
		.await
		.0,
		403
	);
	let task2 = missing_task(&app, &token).await;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&format!("/api/generation/acme/tasks/{task2}/assign"),
			json!({"policy_id":"research","reason":"denied read"})
		)
		.await
		.0,
		403
	);
	// The denied Subject reads no policy, and the Deployment Administrator
	// never could (#484): the count is read from the store.
	let (_, hidden) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert_eq!(hidden, json!([]));
	let generated: i64 = sqlx::query_scalar(
		"SELECT generated_count FROM generation_policies WHERE tenant = 'acme' AND id = 'research'",
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(generated, 1);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn expiration_cancels_generated_run_before_any_provider_call(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&format!("/api/generation/acme/tasks/{task}/assign"),
			json!({"policy_id":"research","reason":"expires"})
		)
		.await
		.0,
		200
	);
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	sqlx::query(
		&reinhardt::query::Query::update()
			.table(reinhardt::query::Alias::new("generation_requests"))
			.value_expr(
				reinhardt::query::Alias::new("expires_at"),
				reinhardt::query::Expr::cust("CLOCK_TIMESTAMP() - INTERVAL '1 SECOND'"),
			)
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	worker.worker_once().await.unwrap();
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.control.as_str(), "PAUSED");
	assert_eq!(run.phase().as_str(), "READY");
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	worker.worker_once().await.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"CANCELLED"
	);
	let (_, jobs) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	assert_eq!(jobs[0]["status"], "EXPIRED");
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert!(policies[0].get("allocated_tokens").is_none());
	cleanup(f, &url, &schema).await;
}

/// A policy without token limits (#1012 decision 41) reserves nothing for its
#[rstest::rstest]
#[tokio::test]
async fn stop_commits_during_inflight_inference_and_discards_its_result(
	#[future(awt)]
	#[from(provider_5)]
	fixture: Provider5Fixture,
) {
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();
	let entered = fixture.entered;
	let release = fixture.release;
	let (_, token) = bootstrap_subject(&f, &app, &endpoint).await;
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	let (_, assignment) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"research","reason":"controlled inference"}),
	)
	.await;
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert!(policies[0].get("allocated_tokens").is_none());
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	worker.worker_once().await.unwrap();
	let running = tokio::spawn(async move { worker.worker_once().await.unwrap() });
	tokio::time::timeout(std::time::Duration::from_secs(60), entered.notified())
		.await
		.unwrap();
	let used: i64 = sqlx::query_scalar(
		&reinhardt::query::Query::select()
			.expr(reinhardt::query::SimpleExpr::from(
				reinhardt::query::Expr::col(reinhardt::query::Alias::new("used_tokens")),
			))
			.from(reinhardt::query::Alias::new("generation_budgets"))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(used, 0, "no tokens are charged before provider I/O");
	let stop_app = app.clone();
	let stop_token = token.clone();
	let path = format!(
		"/api/generation/acme/requests/{}/control",
		assignment["generation"]["id"].as_str().unwrap()
	);
	let stop = tokio::spawn(async move {
		request(
			&stop_app,
			&stop_token,
			"POST",
			&path,
			json!({"action":"stop","reason":"stop inference"}),
		)
		.await
	});
	let stopped = tokio::time::timeout(std::time::Duration::from_secs(5), stop)
		.await
		.expect("stop should not wait for the provider response")
		.unwrap();
	assert_eq!(stopped.0, 200, "{:#?}", stopped.1);
	release.notify_one();
	running.await.unwrap();
	let pending = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(pending.control.as_str(), "CANCELLED");
	assert!(json!(pending.state)["data"].get("response").is_none());
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	worker.worker_once().await.unwrap();
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.phase().as_str(), "CANCELLED");
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await)
		.await
		.unwrap()
		.messages
		.into_iter()
		.filter(|message| message.completion.is_some())
		.collect::<Vec<_>>()
		.is_empty()
	);
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert!(policies[0].get("allocated_tokens").is_none());
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn atomic_commit_discards_generated_output_but_settles_its_usage(
	#[future(awt)]
	#[from(provider_6)]
	fixture: Provider6Fixture,
) {
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();
	let entered = fixture.entered;
	let release = fixture.release;
	let calls = fixture.calls;
	let (_, token) = bootstrap_subject(&f, &app, &endpoint).await;
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	let (status, response) = request(
		&app,
		&token,
		"POST",
		"/api/generation/acme/policies/research",
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{response}");
	let task = missing_task(&app, &token).await;
	let (status, assignment) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"research","reason":"atomic inference"}),
	)
	.await;
	assert_eq!(status, 200, "{assignment}");
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	assert!(worker.worker_once().await.unwrap());
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	let waiting = tokio::spawn({
		let worker = worker.clone();
		async move { worker.worker_once().await }
	});
	tokio::time::timeout(std::time::Duration::from_secs(60), entered.notified())
		.await
		.expect("provider must receive the first request");
	let mut transaction = f.store.control_pool.fixture_driver().begin().await.unwrap();
	sqlx::query(
		&Query::update()
			.table(Alias::new("atomic_gate"))
			.value_expr(Alias::new("commit_epoch"), Expr::cust("commit_epoch + 1"))
			.and_where(Expr::col(Alias::new("singleton")).eq(reinhardt::query::Expr::value(true)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *transaction)
	.await
	.unwrap();
	transaction.commit().await.unwrap();
	release.notify_one();
	assert!(
		tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
			.await
			.expect("stale inference must finish")
			.unwrap()
			.unwrap()
	);
	let current = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(current.phase().as_str(), "THINKING");
	assert!(current.recovery.retry.is_some());
	assert!(json!(current.state)["data"].get("response").is_none());
	let reported: Option<i64> = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("reported_tokens"))
			.from(Alias::new("generation_usage"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(reported, Some(12));
	let used: i64 = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("used_tokens"))
			.from(Alias::new("generation_budgets"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(used, 12, "stale output still records reported usage");
	// Await persisted retry eligibility instead of assuming a fixed sleep crosses
	// the deadline measured by PostgreSQL's clock. The step that claims it also
	// calls the provider, which takes a debug build more than 10 seconds.
	tokio::time::timeout(std::time::Duration::from_secs(60), async {
		loop {
			if worker.worker_once().await.unwrap() {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("a due stale-inference retry must be claimed");
	assert_eq!(calls.load(Ordering::SeqCst), 2);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"TOOL_CALL"
	);
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn matching_ordinary_agent_is_reused_without_generation_or_quota(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut bundle, token, task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	bundle["policies"][0]["resources"]["kinds"] = json!([
		"thread",
		"generation_policy",
		"agent",
		"model",
		"tool",
		"run",
		"memory"
	]);
	// Ordinary admission reads the required Source metadata without granting
	// permission to execute another task.
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"required-binding-metadata",
		"effect":"allow",
		"subjects":{"any":true},
		"actions":["registry.read"],
		"resources":{
			"kinds":["source"],
			"ids":["aidash.workspace-observation"]
		}
	}));
	// Every Agent is bound to the built-in Skills (#1349 decision 15), so
	// admission reads their metadata too.
	bundle["policies"].as_array_mut().unwrap().push(json!({
		"id":"builtin-skill-metadata",
		"effect":"allow",
		"subjects":{"any":true},
		"actions":["registry.read"],
		"resources":{
			"kinds":["skill"],
			"ids":aidash_domain::registry::bindings::builtin_skills::IDS
		}
	}));
	bundle["policies"].as_array_mut().unwrap().push(json!({"id":"task-owner","effect":"allow","subjects":{"any":true},"actions":["task.read","task.execute","task.delegate"],"resources":{"kinds":["task"]},"condition":{"op":"eq","left":{"source":"resource","path":"/created_by"},"right":{"source":"literal","value":"alice"}}}));
	assert_eq!(
		request(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	let spec = definition(&app, &token).await;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let path = format!("/api/generation/acme/tasks/{task}/assign");
	let body = json!({"policy_id":"research","reason":"find ordinary executor"});
	let first = request(&app, &token, "POST", &path, body.clone()).await;
	assert_eq!(first.0, 200, "{first:?}");
	assert_eq!(first.1["kind"], "existing");
	assert_eq!(first.1["delegation"]["agent_id"], "research");
	assert_eq!(request(&app, &token, "POST", &path, body).await, first);
	let (_, jobs) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	assert_eq!(jobs, json!([]));
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert_eq!(policies[0]["generated_count"], 0);
	assert!(policies[0].get("allocated_tokens").is_none());
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn disabling_an_existing_policy_remains_possible_after_component_revocation(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let mut spec = definition(&app, &token).await;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"model","version":"1.0.0"},"expected_revision":1,"enabled":false})
		)
		.await
		.0,
		200
	);
	spec["enabled"] = json!(false);
	let (status, disabled) = request(
		&app,
		&token,
		"POST",
		"/api/generation/acme/policies/research",
		json!({"expected_revision":1,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{disabled}");
	assert_eq!(disabled["spec"]["enabled"], false);
	spec["enabled"] = json!(true);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":2,"spec":spec})
		)
		.await
		.0,
		400
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn policy_history_constraint_failure_rolls_back_revision_and_preserves_retry(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	// Arrange: a future history key forces the original database constraint
	// to reject history after the policy CAS has already updated its row.
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	// Only a Tenant Subject writes Generation policy (#484).
	let actor = &token;
	let spec = definition(&app, &token).await;
	let path = "/api/generation/acme/policies/research";
	let (status, initial) = request(
		&app,
		actor,
		"POST",
		path,
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{initial}");
	let collision = Query::insert()
		.into_table(Alias::new("generation_policy_history"))
		.columns(["tenant", "policy_id", "revision", "spec", "actor"].map(Alias::new))
		.values(vec![
			"acme".into(),
			"research".into(),
			2_i64.into(),
			spec.clone().into(),
			"collision-fixture".into(),
		])
		.unwrap()
		.to_string(PostgresQueryBuilder);
	sqlx::query(&collision)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let mut next_spec = spec.clone();
	next_spec["template"]["config"]["instructions"] = json!("A revised template");
	// Act
	let (status, failure) = request(
		&app,
		actor,
		"POST",
		path,
		json!({"expected_revision":1,"spec":next_spec}),
	)
	.await;
	assert_eq!(status, 500, "{failure}");
	// Assert: the failure rolls back the protected policy update.
	let (_, saved) = request(
		&app,
		actor,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert_eq!(saved[0], initial);
	let history_query = Query::select()
		.columns(["revision", "spec", "actor"].map(Alias::new))
		.from(Alias::new("generation_policy_history"))
		.and_where(Expr::col("tenant").eq(Expr::value("acme")))
		.and_where(Expr::col("policy_id").eq(Expr::value("research")))
		.order_by(Alias::new("revision"), Order::Asc)
		.to_string(PostgresQueryBuilder);
	let history: Vec<(i64, Value, String)> = sqlx::query_as(&history_query)
		.fetch_all(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let expected_actor = "alice";
	assert_eq!(
		history,
		vec![
			(1, spec.clone(), expected_actor.into()),
			(2, spec.clone(), "collision-fixture".into())
		]
	);
	let remove_collision = Query::delete()
		.from_table(Alias::new("generation_policy_history"))
		.and_where(Expr::col("tenant").eq(Expr::value("acme")))
		.and_where(Expr::col("policy_id").eq(Expr::value("research")))
		.and_where(Expr::col("revision").eq(Expr::value(2_i64)))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&remove_collision)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let (status, retried) = request(
		&app,
		actor,
		"POST",
		path,
		json!({"expected_revision":1,"spec":next_spec}),
	)
	.await;
	assert_eq!(status, 200, "{retried}");
	assert_eq!(retried["revision"], 2);
	let history: Vec<(i64, Value, String)> = sqlx::query_as(&history_query)
		.fetch_all(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(
		history,
		vec![
			(1, spec, expected_actor.into()),
			(2, next_spec, expected_actor.into())
		]
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case("max_agents")]
#[case("max_concurrent")]
#[tokio::test]
async fn count_and_concurrency_limits_are_independent(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] limit: &str,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let mut spec = definition(&app, &token).await;
	spec["limits"][limit] = json!(1);
	if limit == "max_agents" {
		spec["limits"]["max_concurrent"] = json!(1);
	}
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let first = missing_task(&app, &token).await;
	let (status, first) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{first}/assign"),
		json!({"policy_id":"research","reason":"first reservation"}),
	)
	.await;
	assert_eq!(status, 200, "{first}");
	if limit == "max_agents" {
		assert_eq!(
			request(
				&app,
				&token,
				"POST",
				&format!(
					"/api/generation/acme/requests/{}/control",
					first["generation"]["id"].as_str().unwrap()
				),
				json!({"action":"deny","reason":"lifetime count must remain"})
			)
			.await
			.0,
			200
		);
	}
	let second = missing_task(&app, &token).await;
	let path = format!("/api/generation/acme/tasks/{second}/assign");
	let body = json!({"policy_id":"research","reason":"second reservation"});
	assert_eq!(
		request(&app, &token, "POST", &path, body.clone()).await.0,
		409,
		"{limit} must independently reject admission"
	);
	let count: i64 = sqlx::query_scalar(
		&reinhardt::query::Query::select()
			.expr(reinhardt::query::Expr::cust("COUNT(*)"))
			.from(reinhardt::query::Alias::new("generation_requests"))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		count, 1,
		"rejected request must leave no partial definition"
	);
	spec["limits"][limit] = json!(2);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":1,"spec":spec})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		request(&app, &token, "POST", &path, body).await.0,
		200,
		"raising only {limit} must admit the same task"
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn generated_permission_attributes_deny_tools_without_losing_the_pending_call(
	#[future(awt)]
	#[from(provider_7)]
	fixture: Provider7Fixture,
) {
	let (f, url, schema) = fixture.application.runtime.parts();
	let app = fixture.application.application;
	let server = fixture.server;
	let endpoint = server.url.clone();
	let effects = fixture.effects;
	let (mut bundle, token) = bootstrap_subject(&f, &app, &endpoint).await;
	bundle["policies"].as_array_mut().unwrap().push(json!({"id":"deny-research-tools","effect":"deny","subjects":{"kinds":["agent"]},"actions":["tool.invoke"],"resources":{"kinds":["tool"]},"condition":{"op":"eq","left":{"source":"subject","path":"/team"},"right":{"source":"literal","value":"research"}}}));
	assert_eq!(
		request(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&format!("/api/generation/acme/tasks/{task}/assign"),
			json!({"policy_id":"research","reason":"restricted specialist"})
		)
		.await
		.0,
		200
	);
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	for _ in 0..3 {
		worker.worker_once().await.unwrap();
	}
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.phase().as_str(), "TOOL_CALL");
	assert_eq!(run.control.as_str(), "PAUSED");
	assert_eq!(json!(run.state)["data"]["cursor"], 0);
	assert_eq!(effects.load(Ordering::SeqCst), 0);
	let snapshot = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.store.pool.clone(),
		}
		.snapshot(outside, "acme")
		.await
	})
	.await
	.unwrap();
	let mut bundle = json!(snapshot.bundle);
	bundle["policies"].as_array_mut().unwrap().pop();
	assert_eq!(
		request(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":snapshot.revision,"bundle":bundle})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&format!("/api/executions/{}/control", run.id),
			json!({"action":"resume"})
		)
		.await
		.0,
		200
	);
	for _ in 0..12 {
		worker.worker_once().await.unwrap();
		let current = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
		if current.phase().as_str() == "COMPLETED" {
			break;
		}
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
	assert_eq!(effects.load(Ordering::SeqCst), 1);
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn generation_visibility_paginates_and_cannot_override_later_event_ownership(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token, other_task) = bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let spec = definition(&app, &token).await;
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			"/api/generation/acme/policies/research",
			json!({"expected_revision":0,"spec":spec})
		)
		.await
		.0,
		200
	);
	let task = missing_task(&app, &token).await;
	let (status, assignment) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"research","reason":"missing specialist"}),
	)
	.await;
	assert_eq!(status, 200, "{assignment}");
	let job = &assignment["generation"];
	let job_id: uuid::Uuid = job["id"].as_str().unwrap().parse().unwrap();
	// More than a page of newer denied requests must not hide the older visible one.
	{
		for n in 1..=201 {
			let child = uuid::Uuid::new_v4();
			let source = Query::select()
				.expr(Expr::value(child))
				.column(Alias::new("thread_id"))
				.expr(Expr::val("Hidden"))
				.expr(Expr::val("Fixture"))
				.expr(Expr::cust("'{}'::jsonb"))
				.expr(Expr::val("fixture"))
				.expr(Expr::val(format!("hidden-{n}")))
				.column(Alias::new("tenant"))
				.from(Alias::new("tasks"))
				.and_where(
					Expr::col(Alias::new("id"))
						.eq(Expr::value(task.parse::<uuid::Uuid>().unwrap())),
				)
				.to_owned();
			let mut seed = f
				.store
				.pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
			aidash_server::database::lock_order::execute_fresh_row(
				&mut *seed,
				aidash_server::database::lock_order::LockResource::Tasks,
				aidash_server::database::lock_order::LockKey::All,
				None,
				|insert| {
					insert
						.columns(
							[
								"id",
								"thread_id",
								"title",
								"description",
								"requirements",
								"created_by",
								"creation_key",
								"tenant",
							]
							.map(Alias::new),
						)
						.from_subquery(source);
				},
			)
			.await
			.unwrap();
			seed.commit().await.unwrap();
			let fields = [
				"id",
				"tenant",
				"policy_id",
				"policy_revision",
				"task_id",
				"thread_id",
				"credential_id",
				"root_subject",
				"subject_chain",
				"agent_id",
				"agent_version",
				"definition",
				"status",
				"reason",
				"depth",
				"expires_at",
				"node",
				"home_node",
				"local_task_id",
				"local_thread_id",
			];
			let mut source = Query::select();
			for field in fields {
				match field {
					"local_task_id" => {
						source.expr(Expr::value(child));
					}
					"local_thread_id" => {
						source.column(Alias::new("thread_id"));
					}
					"id" => {
						source.expr(Expr::cust("gen_random_uuid()"));
					}
					"task_id" => {
						source.expr(Expr::value(child));
					}
					"root_subject" => {
						source.expr(Expr::val("hidden"));
					}
					"agent_id" => {
						source.expr(Expr::val(format!("hidden-{child}")));
					}
					_ => {
						source.column(Alias::new(field));
					}
				}
			}
			source
				.from(Alias::new("generation_requests"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(job_id)));
			sqlx::query(
				&Query::insert()
					.into_table(Alias::new("generation_requests"))
					.columns(fields.map(Alias::new))
					.from_subquery(source)
					.to_string(PostgresQueryBuilder),
			)
			.execute(f.store.pool.fixture_driver())
			.await
			.unwrap();
		}
	}
	assert_eq!(
		request(
			&app,
			&token,
			"POST",
			&format!("/api/tasks/{other_task}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}})
		)
		.await
		.0,
		200
	);
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	{
		let query_bind_1 = run.thread_id;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("authorization_threads"))
				.value_expr(
					reinhardt::query::Alias::new("owner_subject"),
					reinhardt::query::Expr::cust("'bob'"),
				)
				.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
					"(thread_id = ?)".to_owned(),
					vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	policy["policies"].as_array_mut().unwrap().extend([
        json!({"id":"hidden-generations","effect":"deny","subjects":{"any":true},"actions":["generation.read"],"resources":{"kinds":["generation"]},"condition":{"op":"eq","left":{"source":"resource","path":"/root_subject"},"right":{"source":"literal","value":"hidden"}}}),
        json!({"id":"other-owner","effect":"deny","subjects":{"any":true},"actions":["run.read"],"resources":{"kinds":["run"]},"condition":{"op":"eq","left":{"source":"resource","path":"/owner"},"right":{"source":"literal","value":"bob"}}}),
    ]);
	assert_eq!(
		request(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"POST",
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	let (status, visible) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{visible}");
	assert_eq!(visible.as_array().unwrap().len(), 1);
	assert_eq!(visible[0]["id"], job["id"]);
	let after: i64 = sqlx::query_scalar(
		&reinhardt::query::Query::select()
			.expr(reinhardt::query::Expr::cust("MAX(sequence)"))
			.from(reinhardt::query::Alias::new("events"))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	f.store
		.event(
			&mut tx,
			Some(job["thread_id"].as_str().unwrap().parse().unwrap()),
			"generation.changed",
			json!({"id":job_id}),
		)
		.await
		.unwrap();
	f.store
		.event(
			&mut tx,
			Some(run.thread_id),
			"execution.updated",
			json!({"run_id":run.id}),
		)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let (status, events) = request(
		&app,
		&token,
		"GET",
		&format!("/api/events?after={after}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{events}");
	assert_eq!(
		events["events"].as_array().unwrap().len(),
		1,
		"the preceding generation context must not overwrite the next run's owner"
	);
	assert_eq!(events["events"][0]["kind"], "generation.changed");
	cleanup(f, &url, &schema).await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

#[rstest::fixture]
fn provider_1_router() -> upstream_fixtures::RouterFuture {
	async move {

	let server=reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(|request: reinhardt::Request| {let body = request.json::<Value>().unwrap();async move {
        assert_eq!(body["model"],"fixture");
        reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Specialist result"}}],"usage":{"prompt_tokens":120,"completion_tokens":20}})).unwrap()
    }})).into_server_router();



Arc::new(server) }.boxed().shared()
}

struct Provider1Fixture {
	application: common::ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
}

#[rstest::fixture]
fn provider_1(
	#[from(common::runtime)] _runtime: common::RuntimeFuture,
	#[from(provider_1_router)] _router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	application: common::ApplicationFuture,
) -> BoxFuture<'static, Provider1Fixture> {
	async move {
		Provider1Fixture {
			application: application.await,
			server: server.await,
		}
	}
	.boxed()
}

#[rstest::fixture]
fn provider_2_router() -> upstream_fixtures::RouterFuture {
	async move {

	let server=reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(|_request: reinhardt::Request| async {
        reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":"create-child","type":"function","function":{"name":"task_create","arguments":json!({"title":"Child specialist","description":"Nested generation","requirements":{"capability":"special.research"}}).to_string()}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":10}})).unwrap()
    })).into_server_router();



Arc::new(server) }.boxed().shared()
}

struct Provider2Fixture {
	application: common::ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
}

#[rstest::fixture]
fn provider_2(
	#[from(common::runtime)] _runtime: common::RuntimeFuture,
	#[from(provider_2_router)] _router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	application: common::ApplicationFuture,
) -> BoxFuture<'static, Provider2Fixture> {
	async move {
		Provider2Fixture {
			application: application.await,
			server: server.await,
		}
	}
	.boxed()
}

#[rstest::fixture]
fn provider_3_calls() -> Arc<std::sync::atomic::AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn provider_3_router(
	#[from(provider_3_calls)] calls: Arc<std::sync::atomic::AtomicUsize>,
) -> upstream_fixtures::RouterFuture {
	async move {
		let count = calls.clone();
		let server = reinhardt::test::stub::StubRouter::new()
			.route("/v1/chat/completions", http::Method::POST, reply(move |_request: reinhardt::Request| {
				let count = count.clone();
				async move {
					let response = match count.fetch_add(1, Ordering::SeqCst) {
						0 => json!({
							"choices":[{"index":0,"finish_reason":"tool_calls","message":{
								"role":"assistant","content":null,"tool_calls":[{"id":"observe","type":"function",
								"function":{"name":"thread_observe","arguments":"{}"}}]
							}}],
							"usage":{"completion_tokens":1}
						}),
						1 => json!({
							"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Observed"}}],
							"usage":{"prompt_tokens":10,"completion_tokens":2}
						}),
						_ => panic!("unexpected extra inference"),
					};
					reinhardt::Response::ok().with_json(&response).unwrap()
				}
			}))
			.into_server_router();
		Arc::new(server)
	}
	.boxed()
	.shared()
}

struct Provider3Fixture {
	application: common::ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[rstest::fixture]
fn provider_3(
	#[from(provider_3_calls)] calls: Arc<std::sync::atomic::AtomicUsize>,
	#[from(common::runtime)] _runtime: common::RuntimeFuture,
	#[from(provider_3_router)]
	#[with(calls.clone())]
	_router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	application: common::ApplicationFuture,
) -> BoxFuture<'static, Provider3Fixture> {
	async move {
		Provider3Fixture {
			application: application.await,
			server: server.await,
			calls,
		}
	}
	.boxed()
}

#[rstest::fixture]
fn provider_4_router() -> upstream_fixtures::RouterFuture {
	async move {

	let server=reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(|request: reinhardt::Request| {let body = request.json::<Value>().unwrap();async move {
        let context:Value=crate::common::captured_context(&body);
        let child=context["snapshot"]["thread"]["tasks"].as_array().unwrap().iter().find(|t|t["parent_id"]==context["snapshot"]["task"]["id"]);
        let (name,arguments)=if let Some(child)=child {("task_assign",json!({"task_id":child["id"],"policy_id":"research","reason":"nested specialist"}))}else{("task_create",json!({"title":"Child specialist","description":"Nested generation","requirements":{"capability":"special.research"}}))};
        reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":name,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":10}})).unwrap()
    }})).into_server_router();



Arc::new(server) }.boxed().shared()
}

struct Provider4Fixture {
	application: common::ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
}

#[rstest::fixture]
fn provider_4(
	#[from(common::runtime)] _runtime: common::RuntimeFuture,
	#[from(provider_4_router)] _router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	application: common::ApplicationFuture,
) -> BoxFuture<'static, Provider4Fixture> {
	async move {
		Provider4Fixture {
			application: application.await,
			server: server.await,
		}
	}
	.boxed()
}

#[rstest::fixture]
fn provider_5_entered() -> Arc<tokio::sync::Notify> {
	Arc::new(Notify::new())
}

#[rstest::fixture]
fn provider_5_release() -> Arc<tokio::sync::Notify> {
	Arc::new(Notify::new())
}

#[rstest::fixture]
fn provider_5_router(
	#[from(provider_5_entered)] entered: Arc<tokio::sync::Notify>,
	#[from(provider_5_release)] release: Arc<tokio::sync::Notify>,
) -> upstream_fixtures::RouterFuture {
	async move {





	let started = entered.clone();
	let unblock = release.clone();
	let server=reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |_request: reinhardt::Request| {let started=started.clone();let unblock=unblock.clone();async move {
        started.notify_one();unblock.notified().await;
        reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Inflight result"}}],"usage":{"prompt_tokens":10,"completion_tokens":10}})).unwrap()
    }})).into_server_router();



Arc::new(server) }.boxed().shared()
}

struct Provider5Fixture {
	application: common::ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	entered: Arc<tokio::sync::Notify>,
	release: Arc<tokio::sync::Notify>,
}

#[rstest::fixture]
fn provider_5(
	#[from(provider_5_entered)] entered: Arc<tokio::sync::Notify>,
	#[from(provider_5_release)] release: Arc<tokio::sync::Notify>,
	#[from(common::runtime)] _runtime: common::RuntimeFuture,
	#[from(provider_5_router)]
	#[with(entered.clone(), release.clone())]
	_router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	application: common::ApplicationFuture,
) -> BoxFuture<'static, Provider5Fixture> {
	async move {
		Provider5Fixture {
			application: application.await,
			server: server.await,
			entered,
			release,
		}
	}
	.boxed()
}

#[rstest::fixture]
fn provider_6_entered() -> Arc<tokio::sync::Notify> {
	Arc::new(Notify::new())
}

#[rstest::fixture]
fn provider_6_release() -> Arc<tokio::sync::Notify> {
	Arc::new(Notify::new())
}

#[rstest::fixture]
fn provider_6_calls() -> Arc<std::sync::atomic::AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn provider_6_runtime(runtime: common::RuntimeFuture) -> common::RuntimeFuture {
	async move {
		let mut owner = runtime.await;
		owner.federation.config.lease_seconds = 300;
		owner
	}
	.boxed()
	.shared()
}

#[rstest::fixture]
fn provider_6_router(
	#[from(provider_6_entered)] entered: Arc<tokio::sync::Notify>,
	#[from(provider_6_release)] release: Arc<tokio::sync::Notify>,
	#[from(provider_6_calls)] calls: Arc<std::sync::atomic::AtomicUsize>,
) -> upstream_fixtures::RouterFuture {
	async move {








	let provider = reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply({
			let entered = entered.clone();
			let release = release.clone();
			let calls = calls.clone();
			move |_request: reinhardt::Request| {
				let entered = entered.clone();
				let release = release.clone();
				let calls = calls.clone();
				async move {
					if calls.fetch_add(1, Ordering::SeqCst) == 0 {
						entered.notify_one();
						release.notified().await;
					}
					reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Generated result"}}],"usage":{"prompt_tokens":10,"completion_tokens":2}})).unwrap()
				}
			}
		})).into_server_router();



Arc::new(provider) }.boxed().shared()
}

struct Provider6Fixture {
	application: common::ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	entered: Arc<tokio::sync::Notify>,
	release: Arc<tokio::sync::Notify>,
	calls: Arc<std::sync::atomic::AtomicUsize>,
}

#[rstest::fixture]
fn provider_6(
	#[from(provider_6_entered)] entered: Arc<tokio::sync::Notify>,
	#[from(provider_6_release)] release: Arc<tokio::sync::Notify>,
	#[from(provider_6_calls)] calls: Arc<std::sync::atomic::AtomicUsize>,
	#[from(provider_6_runtime)] _runtime: common::RuntimeFuture,
	#[from(provider_6_router)]
	#[with(entered.clone(), release.clone(), calls.clone())]
	_router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	application: common::ApplicationFuture,
) -> BoxFuture<'static, Provider6Fixture> {
	async move {
		Provider6Fixture {
			application: application.await,
			server: server.await,
			entered,
			release,
			calls,
		}
	}
	.boxed()
}

#[rstest::fixture]
fn provider_7_effects() -> Arc<std::sync::atomic::AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn provider_7_router(
	#[from(provider_7_effects)] effects: Arc<std::sync::atomic::AtomicUsize>,
) -> upstream_fixtures::RouterFuture {
	async move {



	let count = effects.clone();
	let server=reinhardt::test::stub::StubRouter::new()
.route("/effect", http::Method::POST, reply(move |_request: reinhardt::Request| {let count=count.clone();async move {count.fetch_add(1,Ordering::SeqCst);reinhardt::Response::ok().with_json(&json!({"saved":true})).unwrap()}}))
.route("/v1/chat/completions", http::Method::POST, reply(|request: reinhardt::Request| {let body = request.json::<Value>().unwrap();async move {
            let context:Value=crate::common::captured_context(&body);
            let message=if context["history"].as_array().unwrap().iter().any(|e|e["kind"]=="tool") {json!({"role":"assistant","content":"Approved tool completed"})}
            else {json!({"role":"assistant","content":null,"tool_calls":[{"id":"generated-effect","type":"function","function":{"name":"plugin_0","arguments":"{}"}}]})};
            reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":if message.get("tool_calls").is_some(){"tool_calls"}else{"stop"},"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
        }})).into_server_router();



Arc::new(server) }.boxed().shared()
}

struct Provider7Fixture {
	application: common::ApplicationFixture,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	effects: Arc<std::sync::atomic::AtomicUsize>,
}

#[rstest::fixture]
fn provider_7(
	#[from(provider_7_effects)] effects: Arc<std::sync::atomic::AtomicUsize>,
	#[from(common::runtime)] _runtime: common::RuntimeFuture,
	#[from(provider_7_router)]
	#[with(effects.clone())]
	_router: upstream_fixtures::RouterFuture,
	#[from(async_upstream)]
	#[with(_router.clone())]
	server: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), _runtime.clone())]
	application: common::ApplicationFuture,
) -> BoxFuture<'static, Provider7Fixture> {
	async move {
		Provider7Fixture {
			application: application.await,
			server: server.await,
			effects,
		}
	}
	.boxed()
}

/// The production reconciliation owner must settle deletion even if the Node
/// was restored before maintenance first observed its durable deletion record.
#[rstest::rstest]
#[case::pending(false)]
#[case::active(true)]
#[tokio::test]
async fn node_deletion_settles_generation_once_after_restore(
	#[case] active: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let spec = definition(&app, &token).await;
	let (status, body) = request(
		&app,
		&token,
		"POST",
		"/api/generation/acme/policies/research",
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let target = default_node(&f.store, "acme").await;
	let task = missing_task(&app, &token).await;
	let (status, assignment) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"research","reason":"pending work on deleted node"}),
	)
	.await;
	assert_eq!(status, 200, "{assignment}");
	let id = assignment["generation"]["id"].as_str().unwrap();
	if active {
		let (status, body) = request(
			&app,
			&token,
			"POST",
			&format!("/api/generation/acme/requests/{id}/control"),
			json!({"action":"approve","reason":"activate deletion fixture"}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
		test_root(async |outside| {
			aidash_server::generation::provision::reconcile(outside, &f).await
		})
		.await
		.unwrap();
		assert_eq!(
			aidash_server::database::test_root(async |outside| f
				.store
				.runs(outside, &TEST_FIXTURE)
				.await)
			.await
			.unwrap()
			.len(),
			1
		);
	}
	let base = "/api/tenants/acme/nodes";
	let (status, created) =
		common::administer_node(&f, "acme", base, json!({"label":"Sibling"})).await;
	assert_eq!(status, 201, "{created}");
	let sibling = aidash_domain::nodes::NodeName::parse(created["name"].as_str().unwrap()).unwrap();
	let (status, body) = common::administer_node(
		&f,
		"acme",
		&format!("{base}/{sibling}/default"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{body}");
	// A live sibling uses the same Tenant policy; deleting the target may
	// release only its allocation and must not disable the sibling executor.
	// Model approval was copied when the sibling Node was created.
	for id in ["http", "research"] {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::authorization::Authorization {
				pool: f.store.pool.clone(),
			}
			.set_catalog(
				outside,
				"acme",
				&sibling,
				&aidash_domain::registry::EntityRef {
					id: id.into(),
					version: "1.0.0".into(),
				},
				0,
				true,
				"deployment_administrator",
			)
			.await
		}))
		.await
		.unwrap();
	}
	let sibling_task = missing_task_on_node(&app, &token, &sibling).await;
	let (status, sibling_assignment) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/tasks/{sibling_task}/assign"),
		json!({"policy_id":"research","reason":"independent sibling work"}),
	)
	.await;
	assert_eq!(status, 200, "{sibling_assignment}");
	assert_eq!(
		sibling_assignment["kind"], "generated",
		"{sibling_assignment}"
	);
	let sibling_id = sibling_assignment["generation"]["id"].as_str().unwrap();
	let (status, body) = request(
		&app,
		&token,
		"POST",
		&format!("/api/generation/acme/requests/{sibling_id}/control"),
		json!({"action":"approve","reason":"keep sibling live"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &f).await)
		.await
		.unwrap();
	let (status, body) = common::administer_node(
		&f,
		"acme",
		&format!("{base}/{}/deletion", target.node),
		json!({"confirmation":target.node}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::administer_node(
		&f,
		"acme",
		&format!("{base}/{}/restore", target.node),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{body}");
	for _ in 0..2 {
		test_root(async |outside| {
			aidash_server::generation::provision::reconcile(outside, &f).await
		})
		.await
		.unwrap();
	}
	let (status, jobs) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/requests",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{jobs}");
	let job = jobs
		.as_array()
		.unwrap()
		.iter()
		.find(|job| job["id"] == id)
		.unwrap();
	assert_eq!(job["status"], "STOPPED");
	assert_eq!(job["quota_released"], true);
	let (_, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert!(policies[0].get("allocated_tokens").is_none());
	let sibling_job = jobs
		.as_array()
		.unwrap()
		.iter()
		.find(|job| job["id"] == sibling_id)
		.unwrap();
	assert_eq!(sibling_job["status"], "ACTIVE");
	assert_eq!(sibling_job["quota_released"], false);
	let (_, history) = request(
		&app,
		&token,
		"GET",
		&format!("/api/generation/acme/requests/{id}/history"),
		Value::Null,
	)
	.await;
	assert_eq!(
		history
			.as_array()
			.unwrap()
			.iter()
			.filter(|h| h["status"] == "STOPPED")
			.count(),
		1
	);
	let runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	let sibling_run = runs.iter().find(|run| run.node == sibling).unwrap();
	assert_eq!(sibling_run.control.as_str(), "ACTIVE");
	assert!(!sibling_run.phase().is_terminal());
	let target_runs: Vec<_> = runs.iter().filter(|run| run.node == target.node).collect();
	if active {
		assert_eq!(target_runs.len(), 1);
		assert_eq!(target_runs[0].phase().as_str(), "CANCELLED");
		assert_eq!(target_runs[0].control.as_str(), "CANCELLED");
	} else {
		assert!(target_runs.is_empty());
	}
	cleanup(f, &url, &schema).await;
}

/// A Deployment Administrator, whether the shared bearer or a browser context,
/// holds no Tenant content authority (#484): Agent Generation policy, requests
/// and controls refuse it before any handler runs, nothing is written, and
/// another Tenant's Subject is refused as well.
#[rstest::rstest]
#[case::shared_bearer(false)]
#[case::browser_context(true)]
#[tokio::test]
async fn deployment_administrators_cannot_read_write_or_control_agent_generation(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] browser: bool,
) {
	// Arrange: a Tenant Subject has saved one Generation policy.
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let spec = definition(&app, &token).await;
	let (status, created) = request(
		&app,
		&token,
		"POST",
		"/api/generation/acme/policies/research",
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{created}");
	let administrator = common::BrowserAdministrator::new(&f).await;
	let other = uuid::Uuid::new_v4();
	let routes = [
		(
			"GET",
			"/api/generation/acme/policies".to_owned(),
			Value::Null,
		),
		(
			"POST",
			"/api/generation/acme/policies/research".to_owned(),
			json!({"expected_revision":1,"spec":spec}),
		),
		(
			"GET",
			"/api/generation/acme/requests".to_owned(),
			Value::Null,
		),
		(
			"POST",
			format!("/api/generation/acme/tasks/{other}/assign"),
			json!({"policy_id":"research","reason":"administrator"}),
		),
		(
			"POST",
			format!("/api/generation/acme/requests/{other}/control"),
			json!({"action":"cancel"}),
		),
		(
			"GET",
			format!("/api/generation/acme/requests/{other}/history"),
			Value::Null,
		),
		(
			"GET",
			format!("/api/generation/acme/requests/{other}/usage"),
			Value::Null,
		),
		(
			"GET",
			format!("/api/generation/acme/requests/{other}/spec"),
			Value::Null,
		),
	];

	// Act and Assert: every route refuses the administrator and leaks nothing.
	for (method, path, body) in routes {
		let (status, response) = if browser {
			administrator.send(method, &path, body).await
		} else {
			request(
				&app,
				&common::administrator_token(&f.store.pool).await,
				method,
				&path,
				body,
			)
			.await
		};
		assert_eq!(status, 403, "{method} {path}: {response}");
		assert!(
			!response.to_string().contains("research-template"),
			"{method} {path}: {response}"
		);
	}
	// The policy was not changed, and another Tenant's Subject reads nothing.
	let (status, saved) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(saved[0]["revision"], 1);
	let globex = common::tenant_token(&f.store, "globex").await;
	let (status, response) = request(
		&app,
		&globex,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert_eq!(status, 403, "{response}");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn generated_agent_policy_accepts_and_discards_legacy_reservation_limits(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let mut spec = definition(&app, &token).await;
	spec["approval_required"] = json!(false);
	spec["limits"]["token_budget"] = json!(2_000_000);
	let (status, body) = request(
		&app,
		&token,
		"POST",
		"/api/generation/acme/policies/research",
		json!({"expected_revision":0,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let model = json!({
		"id":"large-output-model","version":"1.0.0","kind":"model",
		"name":{"en":"Large output model"},"description":{"en":"Budget fixture"},
		"capabilities":[],"languages":["en"],"tags":[],
		"schema":{"type":"object"},
		"config":{"provider":"openai_compatible","model_id":"google/gemini-3.8-flash",
			"endpoint":"https://openrouter.ai/api/v1","context_window":1048576,"provider_max_output_tokens":65536,
			"modalities":["text"],"cost":{}}
	});
	let (status, body) = request(&app, &token, "POST", "/api/registry", model).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = request(
		&app,
		&token,
		"POST",
		"/api/authorization/acme/catalog",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"large-output-model","version":"1.0.0"},"expected_revision":0,"enabled":true}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	spec["template"]["config"]["model"] = json!({"id":"large-output-model","version":"1.0.0"});
	spec["limits"]["tokens_per_agent"] = json!(1_114_111);
	let (status, body) = request(
		&app,
		&token,
		"POST",
		"/api/generation/acme/policies/research",
		json!({"expected_revision":1,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{body}");

	let (status, policies) = request(
		&app,
		&token,
		"GET",
		"/api/generation/acme/policies",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{policies}");
	let limits = policies[0]["spec"]["limits"].as_object().unwrap();
	assert!(!limits.contains_key("tokens_per_agent"));
	assert!(!limits.contains_key("token_budget"));
	cleanup(f, &url, &schema).await;
}
