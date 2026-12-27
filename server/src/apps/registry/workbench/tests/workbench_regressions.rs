#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::authorization::identity::Actor;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::registry::Registry;
use reinhardt::http::{Handler, Middleware, ViewResult};
use reinhardt::{Request, Response, ServerRouter};
#[path = "../../../execution/tests/support/fixtures.rs"]
mod common;
#[path = "../../../execution/tests/support/mcp.rs"]
mod mcp;

use aidash_server::federation::Federation;
use common::upstream_fixtures as upstream;
use common::{cleanup, request};
use reinhardt::ServerRouter as Router;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use rstest::fixture;
use serde_json::{Value, json};
use std::{
	collections::VecDeque,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicUsize, Ordering},
	},
	time::Duration,
};
use tokio::sync::{Mutex, Notify};
use upstream::reply;

#[derive(Default)]
struct ModelGate {
	paused: AtomicBool,
	arrived: Notify,
	release: Notify,
}

struct Workbench {
	_fixture: common::ApplicationFixture,
	f: Federation,
	app: common::TestApplication,
	url: String,
	schema: String,
	token: String,
	draft: Value,
	responses: Arc<Mutex<VecDeque<Value>>>,
	hits: Arc<AtomicUsize>,
	server: reinhardt::test::fixtures::server::TestServerGuard,
	endpoint: String,
	model_gate: Arc<ModelGate>,
	effect_gate: Arc<ModelGate>,
	effect_hits: Arc<AtomicUsize>,
	effect_reply_invalid: Arc<AtomicBool>,
}

impl Workbench {
	fn path(&self) -> String {
		format!(
			"/api/workbench/drafts/{}",
			self.draft["id"].as_str().unwrap()
		)
	}

	async fn call(&self, method: &str, path: &str, body: Value) -> Value {
		let (status, result) = request(&self.app, &self.token, method, path, body).await;
		assert_eq!(status, 200, "{method} {path}: {result}");
		result
	}

	async fn approve(&self, references: &[Value]) {
		let approvals: Vec<Value> = references.iter()
			.map(|reference| json!({"entry":{"id":reference["id"],"version":reference["version"]},"enabled":true,"expected_revision":0}))
			.collect();
		self.call(
			"POST",
			"/api/authorization/acme/catalog/approvals",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"), "approvals": approvals }),
		)
		.await;
	}

	async fn policy_revision(&self) -> i64 {
		aidash_server::database::test_root(async |outside| {
			aidash_server::authorization::Authorization {
				pool: self.f.store.pool.clone(),
			}
			.snapshot(outside, "acme")
			.await
		})
		.await
		.unwrap()
		.revision
	}

	async fn register(&self) -> Value {
		self.call(
			"POST",
			&format!("{}/register", self.path()),
			json!({"expected_revision":1}),
		)
		.await
	}

	async fn finished(&self, input: Value) -> Value {
		let path = format!("{}/tests", self.path());
		let started = self.call("POST", &path, input).await;
		for _ in 0..200 {
			let sessions = self.call("GET", &path, Value::Null).await;
			let session = sessions
				.as_array()
				.unwrap()
				.iter()
				.find(|s| s["id"] == started["id"])
				.unwrap();
			if session["status"] != "running" {
				return session.clone();
			}
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
		panic!("test session did not finish: {started}");
	}

	async fn observed_finished(&self, started: &Value, subject: &str) -> Value {
		let observer = test_root(async |outside| {
			aidash_server::authorization::Authorization {
				pool: self.f.store.pool.clone(),
			}
			.issue_credential(outside, "acme", subject, 3600, "deployment_administrator")
			.await
		})
		.await
		.unwrap()
		.token;
		let mut finished = Value::Null;
		for _ in 0..200 {
			let (status, sessions) = request(
				&self.app,
				&observer,
				"GET",
				&format!("{}/tests", self.path()),
				Value::Null,
			)
			.await;
			assert_eq!(status, 200, "sessions: {sessions}");
			let session = sessions
				.as_array()
				.unwrap()
				.iter()
				.find(|s| s["id"] == started["id"])
				.unwrap();
			if session["status"] != "running" {
				finished = session.clone();
				break;
			}
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
		finished
	}

	async fn cleanup(self) {
		drop(self.server);
		cleanup(self.f, &self.url, &self.schema).await;
	}
}

#[rstest::fixture]
fn workbench(
	#[future]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
	#[future] provider: WorkbenchProvider,
) -> impl std::future::Future<Output = Workbench> {
	// Heap-own the composed setup future to keep libtest stack use bounded.
	Box::pin(async move {
		let application_fixture = application_fixture.await;
		let provider = provider.await;
		let (f, url, schema) = application_fixture.runtime.parts();
		let app = application_fixture.application.clone();
		let responses = provider.state.responses;
		let hits = provider.state.hits;
		let model_gate = provider.state.model_gate;
		let effect_gate = provider.state.effect_gate;
		let effect_hits = provider.state.effect_hits;
		let effect_reply_invalid = provider.state.effect_reply_invalid;
		let server = provider.server;
		let endpoint = server.url.clone();
		// The model fixture is a Keyless endpoint on loopback (ADR 0036).
		f.store.keyless.permit_origin_of(&endpoint).unwrap();
		common::tenant_root(&f, "acme").await;
		for (id, kind, config) in [
			(
				"fixture-model",
				"model",
				json!({"provider":"openai_compatible","model_id":"fixture","endpoint":format!("{endpoint}/v1"),"context_window":65536,"provider_max_output_tokens":2048,"modalities":["text"],"cost":{}}),
			),
			(
				"fixture-tool",
				"tool",
				json!({"registry_deployment":f.config.deployment,"provider":"integration.http@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":format!("{endpoint}/effect"),"replay":"read_only"}}),
			),
		] {
			test_root(async |outside| f.registry
				.register(outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"Fixture"},"config":config})).unwrap(),
				)
				.await).await
				.unwrap();
		}
		assert_eq!(request(&app, &common::administrator_token(&f.store.pool).await, "POST", "/api/authorization/acme", json!({"expected_revision":0,"bundle":{"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]}})).await.0, 200);
		let token = common::subject_credential(&f.store, "acme", "alice").await;
		let (status, draft) = request(&app, &token, "POST", "/api/workbench/drafts", json!({"entry":{"id":"","version":"1.0.0","kind":"agent","name":{"en":"Regression fixture"},"description":{"en":"Fixture"},"config":{"model":{"id":"fixture-model","version":"1.0.0"},"instructions":"Summarize","bindings":[{"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"fixture-tool","version":"1.0.0"},"alias":"plugin_0","narrow":{}}],"remove_default":["memory_list","memory_grep","memory_read","memory_amend"]}}})).await;
		assert_eq!(status, 200, "draft: {draft}");
		Workbench {
			_fixture: application_fixture,
			f,
			app,
			url,
			schema,
			token,
			draft,
			responses,
			hits,
			server,
			endpoint,
			model_gate,
			effect_gate,
			effect_hits,
			effect_reply_invalid,
		}
	})
}

#[rstest::fixture]
async fn crowded_workbench(#[future(awt)] workbench: Workbench) -> Workbench {
	let wb = workbench;
	// An older shared draft must also survive the invisible newer batch.
	let bob = test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: wb.f.store.pool.clone(),
		}
		.issue_credential(outside, "acme", "bob", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap()
	.token;
	let (status, shared) = request(&wb.app, &bob, "POST", "/api/workbench/drafts", json!({"tenant":"acme","owner":"bob","entry":{
		"id":"","version":"1.0.0","kind":"agent","name":{"en":"Shared fixture"},"description":{"en":"Fixture"},"config":wb.draft["entry"]["config"]
	}})).await;
	assert_eq!(status, 200, "shared draft: {shared}");
	assert_eq!(
		request(
			&wb.app,
			&bob,
			"POST",
			&format!(
				"/api/workbench/drafts/{}/shares",
				shared["id"].as_str().unwrap()
			),
			json!({"subject":"alice","can_edit":false,"enabled":true,"include_documents":false})
		)
		.await
		.0,
		200
	);
	let query = Query::insert()
		.into_table(Alias::new("agent_drafts"))
		.columns(["id", "tenant", "owner", "managed_id", "entry", "documents"].map(Alias::new))
		.from_subquery(
			reinhardt::query::Query::select()
				.expr(Expr::cust("$1"))
				.expr(Expr::cust("'acme'"))
				.expr(Expr::cust("'bob'"))
				.expr(Expr::cust("$2"))
				.expr(Expr::cust("$3"))
				.expr(Expr::cust("'[]'::jsonb"))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	for _ in 0..101 {
		let id = uuid::Uuid::now_v7();
		let mut entry = wb.draft["entry"].clone();
		entry["id"] = json!(id);
		sqlx::query(&query)
			.bind(id)
			.bind(id.to_string())
			.bind(entry)
			.execute(wb.f.store.pool.fixture_driver())
			.await
			.unwrap();
	}
	wb
}

#[rstest::rstest]
#[tokio::test]
async fn draft_list_reaches_authorized_rows_beyond_invisible_batch(
	#[future(awt)] crowded_workbench: Workbench,
) {
	let wb = crowded_workbench;
	let visible = wb.call("GET", "/api/workbench/drafts", Value::Null).await;
	assert_eq!(visible.as_array().unwrap().len(), 2, "visible: {visible}");
	assert!(
		visible
			.as_array()
			.unwrap()
			.iter()
			.any(|row| row["id"] == wb.draft["id"])
	);
	assert!(
		visible
			.as_array()
			.unwrap()
			.iter()
			.any(|row| row["owner"] == "bob")
	);
	wb.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn duplicate_waits_for_concurrent_source_edit_and_rejects_stale_revision(
	#[future(awt)] workbench: Workbench,
) {
	let wb = workbench;
	let mut edit = wb.f.store.pool.fixture_driver().begin().await.unwrap();
	let id: uuid::Uuid = wb.draft["id"].as_str().unwrap().parse().unwrap();
	{
		let query_bind_1 = id;
		sqlx::query(
			&Query::update()
				.table(Alias::new("agent_drafts"))
				.value_expr(Alias::new("revision"), Expr::cust("revision + 1"))
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						),
					),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *edit)
		.await
	}
	.unwrap();
	let app = wb.app.clone();
	let token = wb.token.clone();
	let path = format!("{}/duplicate", wb.path());
	let mut duplicate = tokio::spawn(async move {
		request(&app, &token, "POST", &path, json!({"expected_revision":1})).await
	});
	let before_commit = tokio::time::timeout(Duration::from_millis(200), &mut duplicate).await;
	edit.commit().await.unwrap();
	assert!(
		before_commit.is_err(),
		"duplicate copied an unlocked stale source: {before_commit:?}"
	);
	let (status, result) = duplicate.await.unwrap();
	assert_eq!(status, 409, "duplicate: {result}");
	wb.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn registration_omits_private_source_after_documents_are_removed(
	#[future(awt)] workbench: Workbench,
) {
	let wb = workbench;
	let entry = wb.draft["entry"].clone();
	let saved = wb.call("PUT", &wb.path(), json!({"expected_revision":1,"entry":entry,"documents":[{"name":"notes.txt","media_type":"text/plain","text":"Private reference"}]})).await;
	let cleared = wb
		.call(
			"PUT",
			&wb.path(),
			json!({"expected_revision":2,"entry":saved["entry"],"documents":[]}),
		)
		.await;
	assert_eq!(cleared["revision"], 3);
	let registered = wb
		.call(
			"POST",
			&format!("{}/register", wb.path()),
			json!({"expected_revision":3}),
		)
		.await;
	assert!(
		registered["entry"]["config"]
			.get("knowledge_digest")
			.is_none(),
		"registration: {registered}"
	);
	wb.cleanup().await;
}

#[rstest::rstest]
#[case(json!(null))]
#[case(json!({"prompt_tokens":30}))]
#[case(json!({"completion_tokens":5}))]
#[tokio::test]
async fn incomplete_usage_is_recorded_without_blocking_the_test(
	#[future(awt)] workbench: Workbench,
	#[case] usage: Value,
) {
	// #1210 removed Workbench token limits and reservations, so incomplete
	// provider usage no longer verifies or blocks anything: the call, its tool
	// result and the following inference proceed, and the shortfall is recorded.
	let wb = workbench;
	*wb.responses.lock().await = VecDeque::from([
		json!({"choices":[{"finish_reason":"tool_calls","message":{"content":"","tool_calls":[{"id":"call-1","function":{"name":"plugin_0","arguments":"{}"}}]}}],"usage":usage}),
		json!({"choices":[{"finish_reason":"stop","message":{"content":"Complete"}}],"usage":{"prompt_tokens":30,"completion_tokens":5}}),
	]);
	let session = wb.finished(json!({"expected_revision":1,"message":"Use the tool","fixtures":{"plugin_0":{"status":"success","response":{"ok":true}}}})).await;
	assert_eq!(session["status"], "completed", "session: {session}");
	assert_eq!(session["usage"]["usage_complete"], false);
	assert!(session["error"].is_null(), "session: {session}");
	let tool_calls = session["tool_calls"].as_array().unwrap();
	assert_eq!(tool_calls.len(), 1, "session: {session}");
	assert_eq!(tool_calls[0]["name"], "plugin_0");
	assert_eq!(tool_calls[0]["outcome"], "simulated");
	assert_eq!(wb.hits.load(Ordering::SeqCst), 2);
	let calls: Vec<(String, Option<uuid::Uuid>, Option<uuid::Uuid>, String)> = sqlx::query_as(
		"SELECT m.node, m.run_id, m.stint_id, m.outcome
		 FROM model_calls m JOIN inference_usage u ON u.model_call_id = m.id AND u.stint_id IS NULL
		 WHERE m.tenant = 'acme' AND m.purpose = 'workbench_test'
		 ORDER BY m.started_at, m.id",
	)
	.fetch_all(wb.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(calls.len(), 2, "calls: {calls:?}");
	assert!(
		calls.iter().all(|(node, run, stint, outcome)| node
			== &aidash_domain::nodes::NodeName::derived("acme").to_string()
			&& run.is_none()
			&& stint.is_none()
			&& outcome == "accepted"),
		"calls: {calls:?}"
	);

	// Both dispatches stay visible with incomplete usage. They belong to
	// distinct logical calls, so neither is the other's previous request.
	let rows = Query::select()
		.columns(["run_id", "model_call_id", "body"])
		.from("cache_diagnostics")
		.and_where(Expr::col("tenant").eq(Expr::value("acme")))
		.to_string(PostgresQueryBuilder);
	let diagnostics: Vec<(Option<uuid::Uuid>, uuid::Uuid, Value)> = sqlx::query_as(&rows)
		.fetch_all(wb.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(diagnostics.len(), 2);
	assert_ne!(diagnostics[0].1, diagnostics[1].1);
	for (run, _, body) in &diagnostics {
		assert!(run.is_none());
		assert_eq!(body["evidence"]["cause"], "initial");
		assert!(body["evidence"]["previous"].is_null());
		assert!(!body.to_string().contains("Use the tool"));
	}
	let future = chrono::Utc::now() + chrono::Duration::days(31);
	assert_eq!(wb.f.store.prune_cache_diagnostics(future).await.unwrap(), 2);
	let groups = Query::select()
		.columns(["run_id", "model_call_id", "body"])
		.from("cache_daily")
		.and_where(Expr::col("tenant").eq(Expr::value("acme")))
		.to_string(PostgresQueryBuilder);
	let sums: Vec<(Option<uuid::Uuid>, uuid::Uuid, Value)> = sqlx::query_as(&groups)
		.fetch_all(wb.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(sums.len(), 2);
	for (run, owner, body) in sums {
		assert!(run.is_none());
		assert!(diagnostics.iter().any(|entry| entry.1 == owner));
		assert_eq!(body["attempts"], 1);
		assert!(body.get("snapshot").is_none());
	}

	wb.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn expired_real_tests_keep_profile_and_continuation_metadata_in_trust(
	#[future(awt)] workbench: Workbench,
) {
	let wb = workbench;
	assert_eq!(request(&wb.app, &wb.token, "PUT", "/api/workbench/test-profiles/acme/sandbox", json!({"expected_revision":0,"enabled":true,"rules":[{"tool":{"id":"fixture-tool","version":"1.0.0"},"endpoint":format!("{}/test-effect", wb.endpoint),"read_only_verified":true,"allowed_actions":["read"],"allowed_resources":["sandbox"]}]})).await.0, 200);
	let first = wb
		.finished(
			json!({"expected_revision":1,"message":"First","mode":"real","profile_id":"sandbox"}),
		)
		.await;
	assert_eq!(first["status"], "completed", "first: {first}");
	let second = wb.finished(json!({"expected_revision":1,"message":"Continue","mode":"real","profile_id":"sandbox","continue_from":first["id"],"fixtures":{"private_fixture":{"status":"success","response":{"private":"payload"}}}})).await;
	assert_eq!(second["status"], "completed", "second: {second}");
	let second_id: uuid::Uuid = second["id"].as_str().unwrap().parse().unwrap();
	sqlx::query("UPDATE agent_test_sessions SET scenario = scenario || $1 WHERE id = $2")
		.bind(json!({"starter_identity": uuid::Uuid::new_v4(), "starter_subject": "alice", "pending_approval": {"call": {"arguments": {"private": "approval payload"}}}}))
		.bind(second_id).execute(wb.f.store.pool.fixture_driver()).await.unwrap();
	wb.register().await;
	sqlx::query(
		&Query::update()
			.table(Alias::new("agent_test_sessions"))
			.value_expr(
				Alias::new("expires_at"),
				Expr::cust("clock_timestamp() - interval '1 day'"),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(wb.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| {
			aidash_server::workbench::purge_expired(outside, &wb.f.store.pool).await
		})
		.await
		.unwrap(),
		2
	);
	let sessions = wb
		.call("GET", &format!("{}/tests", wb.path()), Value::Null)
		.await;
	let continued = sessions
		.as_array()
		.unwrap()
		.iter()
		.find(|s| s["id"] == second["id"])
		.unwrap();
	assert_eq!(continued["scenario"]["mode"], "real");
	assert_eq!(continued["scenario"]["profile_id"], "sandbox");
	assert_eq!(continued["scenario"]["profile_revision"], 1);
	assert_eq!(continued["scenario"]["continue_from"], first["id"]);
	assert!(continued["scenario"].get("fixtures").is_none());
	let stored: Value =
		sqlx::query_scalar("SELECT scenario FROM agent_test_sessions WHERE id = $1")
			.bind(second_id)
			.fetch_one(wb.f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert!(stored.get("starter_identity").is_none());
	assert!(stored.get("starter_subject").is_none());
	assert!(stored.get("pending_approval").is_none());
	assert_eq!(continued["conversation"], Value::Null);
	assert_eq!(continued["tool_calls"], Value::Null);
	let inspection = wb
		.call(
			"GET",
			&format!(
				"/api/workbench/versions/{}/1.0.0",
				wb.draft["entry"]["id"].as_str().unwrap()
			),
			Value::Null,
		)
		.await;
	assert_eq!(inspection["test_evidence"].as_array().unwrap().len(), 2);
	for evidence in inspection["test_evidence"].as_array().unwrap() {
		assert_eq!(evidence["mode"], "real");
		assert_eq!(evidence["profile_id"], "sandbox");
		assert_eq!(evidence["profile_revision"], 1);
		assert!(evidence["expired_at"].is_string());
	}
	wb.cleanup().await;
}

#[rstest::fixture]
async fn expired_incidents(#[future(awt)] workbench: Workbench) -> Workbench {
	let wb = workbench;
	wb.register().await;
	let path = format!(
		"/api/workbench/versions/{}/1.0.0/incidents",
		wb.draft["entry"]["id"].as_str().unwrap()
	);
	for _ in 0..101 {
		wb.call("POST", &path, json!({"severity":"medium","owner":"alice","notes":"Fixture","evidence":[{"title":"Copy","content":"Retained payload"}]})).await;
	}
	sqlx::query(
		&Query::update()
			.table(Alias::new("agent_incidents"))
			.value_expr(Alias::new("status"), Expr::value("resolved"))
			.value_expr(
				Alias::new("evidence_expires_at"),
				Expr::cust("clock_timestamp() - interval '1 day'"),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(wb.f.store.pool.fixture_driver())
	.await
	.unwrap();
	wb
}

#[rstest::rstest]
#[tokio::test]
async fn incident_expiry_drains_multiple_batches_in_one_invocation(
	#[future(awt)] expired_incidents: Workbench,
) {
	let wb = expired_incidents;
	assert_eq!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::workbench::purge_incident_evidence(outside, &wb.f.store.pool).await
		}))
		.await
		.unwrap(),
		101
	);
	let copies: Vec<Value> = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("evidence"))
			.from(Alias::new("agent_incidents"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(wb.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(copies.len(), 101);
	assert!(
		copies
			.iter()
			.all(|copy| copy[0]["content"].is_null() && copy[0]["sha256"].is_string())
	);
	assert_eq!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::workbench::purge_incident_evidence(outside, &wb.f.store.pool).await
		}))
		.await
		.unwrap(),
		0
	);
	wb.cleanup().await;
}

#[rstest::rstest]
#[case(true, false)]
#[case(false, true)]
#[case(true, true)]
#[tokio::test]
async fn trust_permissions_use_worker_transport_and_registry_read(
	#[future(awt)] workbench: Workbench,
	#[case] worker_allowed: bool,
	#[case] registry_allowed: bool,
) {
	let wb = workbench;
	let registered = wb.register().await;
	wb.approve(&[
		json!({"id":"fixture-tool","version":"1.0.0"}),
		json!({"id":"fixture-model","version":"1.0.0"}),
		registered["entry"].clone(),
	])
	.await;
	let mut policies = vec![
		json!({"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}),
	];
	if registry_allowed {
		policies.push(json!({"id":"transport","effect":"deny","subjects":{"any":true},"actions":["model.infer"],"resources":{"kinds":["model"]},"condition":{"op":"eq","left":{"source":"environment","path":"/transport"},"right":{"source":"literal","value":if worker_allowed { "api" } else { "worker" }}}}));
	}
	if !registry_allowed {
		policies.push(json!({"id":"registry","effect":"deny","subjects":{"any":true},"actions":["registry.read"],"resources":{"kinds":["model"]}}));
	}
	assert_eq!(request(&wb.app, &common::administrator_token(&wb.f.store.pool).await, "POST", "/api/authorization/acme", json!({"expected_revision":wb.policy_revision().await,"bundle":{"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},"policies":policies}})).await.0, 200);
	let path = format!(
		"/api/workbench/versions/{}/1.0.0/permissions",
		wb.draft["entry"]["id"].as_str().unwrap()
	);
	let context = wb
		.call("POST", &path, json!({"tenant":"acme","subject":"alice"}))
		.await;
	let model = context["rows"]
		.as_array()
		.unwrap()
		.iter()
		.find(|row| row["kind"] == "model")
		.unwrap();
	assert_eq!(
		model["policy_allowed"], worker_allowed,
		"context: {context}"
	);
	assert_eq!(
		model["registry_read_allowed"], registry_allowed,
		"context: {context}"
	);
	assert_eq!(
		model["effective_for_component"],
		worker_allowed && registry_allowed
	);
	wb.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn registry_reload_preserves_registered_behavior_flags(#[future(awt)] workbench: Workbench) {
	let wb = workbench;
	let registered = wb.register().await;
	let entry: aidash_server::registry::Entry =
		serde_json::from_value(registered["entry"].clone()).unwrap();
	let reloaded = Registry::new(wb.f.store.pool.clone(), &wb.f.config.deployment).unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| reloaded
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&entry.id,
				&entry.version
			)
			.await)
		.await
		.unwrap(),
		entry
	);
	wb.cleanup().await;
}

#[rstest::fixture]
async fn revoked_workbench(
	#[future(awt)] workbench: Workbench,
) -> (Workbench, common::TestApplication) {
	let wb = workbench;
	let authorization = aidash_server::authorization::Authorization {
		pool: wb.f.store.pool.clone(),
	};
	let actor = aidash_server::database::test_root(async |outside| {
		authorization.authenticate(outside, &wb.token).await
	})
	.await
	.unwrap();
	let credential = test_root(async |outside| authorization.credentials(outside, "acme").await)
		.await
		.unwrap()
		.remove(0);
	test_root(async |outside| {
		authorization
			.revoke_credential(outside, "acme", credential.id)
			.await
	})
	.await
	.unwrap();
	// Act: capture this scenario actor after the domain authority mutation.
	let app = captured_actor_application(&wb.f, actor).await;
	(wb, app)
}

#[rstest::rstest]
#[tokio::test]
async fn draft_mutation_rechecks_the_authenticated_credential_before_commit(
	#[future(awt)] revoked_workbench: (Workbench, common::TestApplication),
) {
	let (wb, app) = revoked_workbench;
	let (status, result) = request(&app, &wb.token, "PUT", &wb.path(), json!({"expected_revision":1,"entry":wb.draft["entry"],"documents":[],"release_notes":"Must not commit"})).await;
	assert_eq!(status, 401, "revoked actor: {result}");
	let (revision, release_notes): (i64, String) =
		sqlx::query_as("SELECT revision, release_notes FROM agent_drafts WHERE id = $1")
			.bind(uuid::Uuid::parse_str(wb.draft["id"].as_str().unwrap()).unwrap())
			.fetch_one(wb.f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(revision, 1);
	assert_eq!(release_notes, "");
	wb.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn agent_rejects_removed_cluster_field(#[future(awt)] workbench: Workbench) {
	let wb = workbench;
	let mut entry = wb.draft["entry"].clone();
	entry["config"]["cluster"] = Value::Null;
	let (status, body) = request(&wb.app, &wb.token, "POST", "/api/registry", entry).await;
	assert_eq!(status, 400, "{body}");
	assert!(body.to_string().contains("cluster"), "{body}");
	wb.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn registered_agents_cannot_be_wrapped_in_retired_clusters(
	#[future(awt)] workbench: Workbench,
) {
	let wb = workbench;
	let coordinator = wb.register().await;
	for id in ["fixture-cluster-one", "fixture-cluster-two"] {
		let (status, body) = request(&wb.app, &wb.token, "POST", "/api/registry", json!({"id":id,"version":"1.0.0","kind":"cluster","name":{"en":id},"description":{"en":"Fixture"},"config":{"coordinator":{"id":coordinator["entry"]["id"],"version":"1.0.0"}}})).await;
		assert_eq!(status, 400, "{body}");
	}
	wb.cleanup().await;
}

#[rstest::fixture]
async fn hidden_incident_backlog(
	#[default(false)] other_tenant: bool,
	#[future(awt)] workbench: Workbench,
) -> (Workbench, Value) {
	let wb = workbench;
	let registered = wb.register().await;
	let path = format!(
		"/api/workbench/versions/{}/1.0.0/incidents",
		wb.draft["entry"]["id"].as_str().unwrap()
	);
	let older = wb
		.call(
			"POST",
			&path,
			json!({"severity":"medium","owner":"alice","notes":"Older authorized incident"}),
		)
		.await;
	if other_tenant {
		common::tenant_root(&wb.f, "other").await;
		assert_eq!(request(&wb.app, &common::administrator_token(&wb.f.store.pool).await, "POST", "/api/authorization/other", json!({"expected_revision":0,"bundle":{"tenant":"other","subjects":{"bob":{"kind":"user"}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]}})).await.0, 200);
		let acme = aidash_domain::tenancy::TenantName::new("acme").unwrap();
		let other = aidash_domain::tenancy::TenantName::new("other").unwrap();
		for id in ["fixture-model", "fixture-tool"] {
			let entry = aidash_server::database::test_root(async |outside| {
				wb.f.registry.get(outside, &acme, id, "1.0.0").await
			})
			.await
			.unwrap();
			test_root(async |outside| wb.f.registry.register(outside, &other, entry).await)
				.await
				.unwrap();
		}
		let mut agent: aidash_server::registry::Entry =
			serde_json::from_value(registered["entry"].clone()).unwrap();
		agent.binding_normalization = None;
		test_root(async |outside| wb.f.registry.register(outside, &other, agent).await)
			.await
			.unwrap();
	}
	let mut hidden = Vec::new();
	// Bob files the incidents in his own Tenant: a Deployment Administrator
	// holds no Tenant content authority (#484).
	let bob = common::subject_credential(
		&wb.f.store,
		if other_tenant { "other" } else { "acme" },
		"bob",
	)
	.await;
	for _ in 0..101 {
		let (status, incident) = request(&wb.app, &bob, "POST", &path, json!({"tenant":if other_tenant {"other"} else {"acme"},"severity":"medium","owner":"bob","notes":"Inaccessible incident"})).await;
		assert_eq!(status, 200, "incident: {incident}");
		hidden.push(incident["id"].clone());
	}
	if !other_tenant {
		assert_eq!(request(&wb.app, &common::administrator_token(&wb.f.store.pool).await, "POST", "/api/authorization/acme", json!({"expected_revision":1,"bundle":{"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},{"id":"incident-denial","effect":"deny","subjects":{"any":true},"actions":["agent_incident.read"],"resources":{"kinds":["agent_incident"],"ids":hidden}}]}})).await.0, 200);
	}
	(wb, older)
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn incident_list_reaches_older_authorized_rows(
	#[case] _other_tenant: bool,
	#[future(awt)]
	#[with(_other_tenant)]
	hidden_incident_backlog: (Workbench, Value),
) {
	let (wb, older) = hidden_incident_backlog;
	let visible = wb
		.call(
			"GET",
			&format!(
				"/api/workbench/versions/{}/1.0.0/incidents",
				wb.draft["entry"]["id"].as_str().unwrap()
			),
			Value::Null,
		)
		.await;
	assert_eq!(visible.as_array().unwrap().len(), 1, "incidents: {visible}");
	assert_eq!(visible[0]["id"], older["id"]);
	wb.cleanup().await;
}

#[rstest::fixture]
fn model_waiting_for_real_tool(
	#[default(false)] shared: bool,
	#[future] workbench: Workbench,
) -> impl std::future::Future<Output = (Workbench, Value)> {
	// Heap-own the composed setup future to keep libtest stack use bounded.
	Box::pin(async move {
		let workbench = workbench.await;
		let wb = workbench;
		*wb.responses.lock().await = VecDeque::from([
			json!({"choices":[{"finish_reason":"tool_calls","message":{"content":"","tool_calls":[{"id":"real-call","function":{"name":"plugin_0","arguments":"{\"action\":\"read\",\"resource\":\"sandbox\"}"}}]}}],"usage":{"prompt_tokens":30,"completion_tokens":5}}),
		]);
		assert_eq!(request(&wb.app, &wb.token, "PUT", "/api/workbench/test-profiles/acme/sandbox", json!({"expected_revision":0,"enabled":true,"rules":[{"tool":{"id":"fixture-tool","version":"1.0.0"},"endpoint":format!("{}/test-effect",wb.endpoint),"read_only_verified":true,"allowed_actions":["read"],"allowed_resources":["sandbox"]}]})).await.0, 200);
		let token = if shared {
			wb.call(
				"POST",
				&format!("{}/shares", wb.path()),
				json!({"subject":"bob","can_edit":true,"enabled":true,"include_documents":false}),
			)
			.await;
			common::subject_credential(&wb.f.store, "acme", "bob").await
		} else {
			wb.token.clone()
		};
		wb.model_gate.paused.store(true, Ordering::SeqCst);
		let (status, session) = request(
			&wb.app,
			&token,
			"POST",
			&format!("{}/tests", wb.path()),
			json!({"expected_revision":1,"message":"Use the tool","mode":"real","profile_id":"sandbox"}),
		)
		.await;
		assert_eq!(status, 200, "session: {session}");
		tokio::time::timeout(Duration::from_secs(5), wb.model_gate.arrived.notified())
			.await
			.expect("model fixture must reach the in-flight boundary");
		(wb, session)
	})
}

#[rstest::rstest]
#[tokio::test]
async fn expired_workbench_dispatch_recovers_and_settles_a_late_provider_report(
	#[future(awt)] model_waiting_for_real_tool: (Workbench, Value),
) {
	let (wb, started) = model_waiting_for_real_tool;
	let pool = wb.f.store.pool.fixture_driver();
	let epoch = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
	let (id, deployment): (uuid::Uuid, String) = sqlx::query_as(
		&Query::update()
			.table("inference_usage")
			.value("recovery_after", epoch)
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("purpose").eq("auxiliary"))
			.and_where(Expr::col("outcome").eq("dispatched"))
			.returning(["model_call_id", "auxiliary_deployment"])
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(deployment, wb.f.store.deployment.as_str());

	let mut other = wb.f.store.clone();
	other.deployment = "aidash://other-recovery-deployment".parse().unwrap();
	assert_eq!(other.close_orphaned_inference().await.unwrap(), 0);

	// One hundred expired, attributed dispatches fill a batch. The older
	// pre-migration attempt must still be selected by the first local pass.
	let backlog_call = uuid::Uuid::new_v4();
	let call_columns = [
		"tenant",
		"node",
		"purpose",
		"model_id",
		"model_version",
		"request_digest",
		"started_at",
	];
	sqlx::query(
		&Query::insert()
			.into_table("model_calls")
			.columns(["id"].into_iter().chain(call_columns))
			.from_subquery(
				Query::select()
					.expr(Expr::value(backlog_call))
					.columns(call_columns)
					.from("model_calls")
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool)
	.await
	.unwrap();
	let usage_columns = [
		"tenant",
		"lease_token",
		"response_epoch",
		"model_id",
		"model_version",
		"projection_version",
		"harness_contract",
		"purpose",
		"estimated_tokens",
		"estimator",
		"estimator_version",
		"estimate_confidence",
		"outcome",
		"created_at",
		"recovery_after",
		"auxiliary_deployment",
	];
	sqlx::query(
		&Query::insert()
			.into_table("inference_usage")
			.columns(
				["attempt_id", "model_call_id"]
					.into_iter()
					.chain(usage_columns),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::cust("gen_random_uuid()"))
					.expr(Expr::value(backlog_call))
					.columns(usage_columns)
					.from("inference_usage")
					.from_subquery(
						Query::select()
							.expr(Expr::cust("generate_series(1, 100)"))
							.to_owned(),
						"batch",
					)
					.and_where(Expr::col("model_call_id").eq(Expr::value(id)))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool)
	.await
	.unwrap();
	sqlx::query(
		&Query::update()
			.table("inference_usage")
			.value("created_at", epoch)
			.value("recovery_after", None::<chrono::DateTime<chrono::Utc>>)
			.value("auxiliary_deployment", None::<String>)
			.and_where(Expr::col("model_call_id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(pool)
	.await
	.unwrap();
	assert_eq!(wb.f.store.close_orphaned_inference().await.unwrap(), 100);
	let state_query = Query::select()
		.columns([
			("model_calls", "outcome"),
			("inference_usage", "outcome"),
			("inference_usage", "input_tokens"),
		])
		.from("model_calls")
		.inner_join(
			"inference_usage",
			Expr::col(("inference_usage", "model_call_id")).equals(("model_calls", "id")),
		)
		.and_where(Expr::col(("model_calls", "id")).eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder);
	let state = || sqlx::query_as::<_, (String, String, Option<i64>)>(&state_query).fetch_one(pool);
	assert_eq!(
		state().await.unwrap(),
		("failed".into(), "unknown".into(), None)
	);
	assert_eq!(wb.f.store.close_orphaned_inference().await.unwrap(), 1);
	assert_eq!(wb.f.store.close_orphaned_inference().await.unwrap(), 0);
	// Prevent the returned tool request from starting a second model call.
	assert_eq!(
		request(
			&wb.app,
			&wb.token,
			"PUT",
			"/api/workbench/test-profiles/acme/sandbox",
			json!({"expected_revision":1,"enabled":false,"rules":[]})
		)
		.await
		.0,
		200
	);
	wb.model_gate.release.notify_one();
	wb.observed_finished(&started, "alice").await;
	assert_eq!(
		state().await.unwrap(),
		("failed".into(), "completed".into(), Some(30))
	);
	let spent: Option<i64> = sqlx::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::sum(Expr::col("unpriced_calls").into()).cast_as("int8"))
			.from("budget_spend")
			.and_where(Expr::col("tenant").eq("acme"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(
		spent,
		Some(1),
		"the late Workbench usage reaches its Budget once"
	);
	wb.cleanup().await;
}

#[rstest::rstest]
#[case("profile")]
#[case("credential")]
#[case("policy")]
#[tokio::test]
async fn pre_dispatch_revocation_is_denied_without_an_unknown_external_outcome(
	#[future(awt)] model_waiting_for_real_tool: (Workbench, Value),
	#[case] revoked: &str,
) {
	let (wb, started) = model_waiting_for_real_tool;
	match revoked {
		"profile" => assert_eq!(request(&wb.app, &wb.token, "PUT", "/api/workbench/test-profiles/acme/sandbox", json!({"expected_revision":1,"enabled":false,"rules":[]})).await.0, 200),
		"credential" => {
			let authorization = aidash_server::authorization::Authorization {pool:wb.f.store.pool.clone()};
			let credential = test_root(async |outside| authorization.credentials(outside, "acme").await).await.unwrap().remove(0);
			test_root(async |outside| authorization.revoke_credential(outside, "acme", credential.id).await).await.unwrap();
		}
		"policy" => assert_eq!(request(&wb.app, &common::administrator_token(&wb.f.store.pool).await, "POST", "/api/authorization/acme", json!({"expected_revision":1,"bundle":{"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},{"id":"test-denial","effect":"deny","subjects":{"any":true},"actions":["agent_draft.test"],"resources":{"kinds":["agent_draft"]}}]}})).await.0, 200),
		_ => unreachable!(),
	}
	wb.model_gate.release.notify_one();
	let finished = wb.observed_finished(&started, "alice").await;
	assert_eq!(wb.effect_hits.load(Ordering::SeqCst), 0);
	assert_eq!(
		finished["status"], "blocked",
		"pre-dispatch {revoked}: {finished}"
	);
	let calls = finished["tool_calls"].as_array().unwrap();
	assert_eq!(calls.len(), 1);
	assert_eq!(calls[0]["outcome"], "denied");
	wb.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_unreadable_response_after_dispatch_preserves_the_unknown_external_outcome(
	#[future(awt)] model_waiting_for_real_tool: (Workbench, Value),
) {
	let (wb, started) = model_waiting_for_real_tool;
	wb.effect_reply_invalid.store(true, Ordering::SeqCst);
	wb.model_gate.release.notify_one();
	let finished = wb.observed_finished(&started, "alice").await;
	assert_eq!(wb.effect_hits.load(Ordering::SeqCst), 1);
	assert_eq!(finished["status"], "outcome_unknown", "session: {finished}");
	assert_eq!(finished["tool_calls"][0]["outcome"], "outcome_unknown");
	wb.cleanup().await;
}

#[rstest::fixture]
async fn production_endpoint_workbench(#[future(awt)] workbench: Workbench) -> Workbench {
	let wb = workbench;
	assert_eq!(request(&wb.app, &wb.token, "POST", "/api/registry", json!({"id":"production-tool","version":"1.0.0","kind":"tool","name":{"en":"Production"},"description":{"en":"Fixture"},"config":{"registry_deployment":wb.f.config.deployment,"provider":"integration.http@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"https://example.com/api","replay":"read_only"}}})).await.0, 200);
	wb
}

#[rstest::rstest]
#[case("https://EXAMPLE.com/api", 400)]
#[case("https://example.com:443/api", 400)]
#[case("https://example.com/other/../api", 400)]
#[case("https://example.com/test", 200)]
#[tokio::test]
async fn real_test_profiles_require_a_distinct_canonical_destination(
	#[future(awt)] production_endpoint_workbench: Workbench,
	#[case] endpoint: &str,
	#[case] expected: u16,
) {
	let wb = production_endpoint_workbench;
	let (status, body) = request(&wb.app, &wb.token, "PUT", "/api/workbench/test-profiles/acme/canonical", json!({"expected_revision":0,"enabled":true,"rules":[{"tool":{"id":"production-tool","version":"1.0.0"},"endpoint":endpoint,"read_only_verified":true,"allowed_actions":["read"],"allowed_resources":["sandbox"]}]})).await;
	assert_eq!(status, expected, "profile: {body}");
	wb.cleanup().await;
}

#[rstest::fixture]
async fn one_step_workbench(#[future(awt)] workbench: Workbench) -> Workbench {
	let mut wb = workbench;
	// Agents have no step limit (#1009); a Workbench test keeps its own.
	let limits_path = "/api/workbench/test-limits/acme";
	let read = wb.call("GET", limits_path, Value::Null).await;
	let mut limits = read["limits"].clone();
	limits["max_steps"] = json!(1);
	wb.call("PUT", limits_path, limits).await;
	let entry = wb.draft["entry"].clone();
	wb.draft = wb
		.call(
			"PUT",
			&wb.path(),
			json!({"expected_revision":1,"entry":entry,"documents":[]}),
		)
		.await;
	*wb.responses.lock().await = VecDeque::from([
		json!({"choices":[{"finish_reason":"tool_calls","message":{"content":"","tool_calls":[{"id":"first-step","function":{"name":"plugin_0","arguments":"{}"}}]}}],"usage":{"prompt_tokens":30,"completion_tokens":5}}),
		json!({"choices":[{"finish_reason":"stop","message":{"content":"Complete"}}],"usage":{"prompt_tokens":30,"completion_tokens":5}}),
	]);
	wb
}

#[rstest::rstest]
#[tokio::test]
async fn behavioral_evidence_cannot_exceed_the_tests_step_limit(
	#[future(awt)] one_step_workbench: Workbench,
) {
	let wb = one_step_workbench;
	let session = wb.finished(json!({"expected_revision":2,"message":"Use the tool","fixtures":{"plugin_0":{"status":"success","response":{"ok":true}}}})).await;
	assert_eq!(session["status"], "blocked", "session: {session}");
	assert_eq!(wb.hits.load(Ordering::SeqCst), 1);
	let registration = wb
		.call(
			"POST",
			&format!("{}/register", wb.path()),
			json!({"expected_revision":2}),
		)
		.await;
	assert_eq!(registration["behavioral_tested"], false);
	wb.cleanup().await;
}

#[rstest::fixture]
async fn incident_event_backlog(#[future(awt)] workbench: Workbench) -> (Workbench, Value) {
	let wb = workbench;
	wb.register().await;
	let incident = wb
		.call(
			"POST",
			&format!(
				"/api/workbench/versions/{}/1.0.0/incidents",
				wb.draft["entry"]["id"].as_str().unwrap()
			),
			json!({"severity":"medium","owner":"alice","notes":"History"}),
		)
		.await;
	let query = Query::insert()
		.into_table(Alias::new("agent_incident_events"))
		.columns(["incident_id", "actor", "change", "tenant"].map(Alias::new))
		.from_subquery(
			reinhardt::query::Query::select()
				.expr(Expr::cust("$1"))
				.expr(Expr::cust("'alice'"))
				.expr(Expr::cust("$2"))
				.expr(Expr::value("acme"))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	for n in 0..501 {
		sqlx::query(&query)
			.bind(uuid::Uuid::parse_str(incident["id"].as_str().unwrap()).unwrap())
			.bind(json!({"sequence":n}))
			.execute(wb.f.store.pool.fixture_driver())
			.await
			.unwrap();
	}
	(wb, incident)
}

#[rstest::rstest]
#[tokio::test]
async fn incident_history_keeps_the_latest_events_in_display_order(
	#[future(awt)] incident_event_backlog: (Workbench, Value),
) {
	let (wb, incident) = incident_event_backlog;
	let events = wb
		.call(
			"GET",
			&format!(
				"/api/workbench/incidents/{}/events",
				incident["id"].as_str().unwrap()
			),
			Value::Null,
		)
		.await;
	let events = events.as_array().unwrap();
	assert_eq!(events.len(), 500);
	assert_eq!(events.first().unwrap()["change"]["sequence"], 1);
	assert_eq!(events.last().unwrap()["change"]["sequence"], 500);
	assert!(
		events
			.windows(2)
			.all(|rows| rows[0]["id"].as_i64().unwrap() < rows[1]["id"].as_i64().unwrap())
	);
	wb.cleanup().await;
}

#[rstest::fixture]
async fn trust_run_backlog(
	#[default("thread.read")] denied_action: &str,
	#[future(awt)] workbench: Workbench,
) -> (Workbench, Value) {
	let wb = workbench;
	wb.register().await;
	let visible =
		wb.f.store
			.create_thread(
				&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
				"alice",
				"Visible history",
			)
			.await
			.unwrap();
	let hidden =
		wb.f.store
			.create_thread(
				&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
				"alice",
				"Hidden history",
			)
			.await
			.unwrap();
	let visible = serde_json::to_value(visible).unwrap();
	let hidden = serde_json::to_value(hidden).unwrap();
	let mut hidden_runs = Vec::new();
	for n in 0..502 {
		let thread = uuid::Uuid::parse_str(if n == 0 {
			visible["id"].as_str().unwrap()
		} else {
			hidden["id"].as_str().unwrap()
		})
		.unwrap();
		let task =
			wb.f.store
				.create_task(
					&TEST_FIXTURE,
					thread,
					&aidash_server::domain::NewTask {
						task_model: None,
						title: "History".into(),
						description: "Fixture".into(),
						goal: None,
						requirements: json!({}),
						dependencies: vec![],
						parent_id: None,
					},
					"alice",
					None,
				)
				.await
				.unwrap();
		let run_id = uuid::Uuid::now_v7();
		let deployment = wb.f.config.deployment.as_str().to_owned();
		let agent_id = wb.draft["entry"]["id"].as_str().unwrap().to_owned();
		let mut tx =
			wb.f.store
				.pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			aidash_server::database::lock_order::LockKey::Uuid(run_id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"task_id",
							"thread_id",
							"home_node",
							"node",
							"agent_id",
							"agent_version",
							"phase",
							"tenant",
						]
						.map(Alias::new),
					)
					.from_subquery(
						reinhardt::query::Query::select()
							.expr(Expr::value(run_id))
							.expr(Expr::value(task.id))
							.expr(Expr::value(thread))
							.expr(reinhardt::query::SimpleExpr::CustomWithExpr(
								"? || '/' || (SELECT node FROM threads WHERE id = ?)".into(),
								vec![Expr::value(deployment).into(), Expr::value(thread).into()],
							))
							.expr(reinhardt::query::SimpleExpr::CustomWithExpr(
								"(SELECT node FROM threads WHERE id = ?)".into(),
								vec![Expr::value(thread).into()],
							))
							.expr(Expr::value(agent_id))
							.expr(Expr::value("1.0.0"))
							.expr(Expr::value("COMPLETED"))
							.expr(reinhardt::query::SimpleExpr::CustomWithExpr(
								"(SELECT tenant FROM threads WHERE id = ?)".into(),
								vec![Expr::value(thread).into()],
							))
							.to_owned(),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		if n > 0 {
			hidden_runs.push(run_id);
		}
	}
	assert_eq!(request(&wb.app,&common::administrator_token(&wb.f.store.pool).await,"POST","/api/authorization/acme",json!({"expected_revision":1,"bundle":{"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},{"id":"hidden-thread","effect":"deny","subjects":{"any":true},"actions":[denied_action],"resources":{"kinds":[if denied_action == "thread.read" {"thread"} else {"run"}],"ids":if denied_action == "thread.read" {json!([hidden["id"]])} else {json!(hidden_runs)}}}]}})).await.0,200);
	(wb, visible)
}

#[rstest::rstest]
#[case("thread.read")]
#[case("run.read")]
#[tokio::test]
async fn trust_inspection_reaches_older_runs_in_authorized_threads(
	#[case] _denied_action: &str,
	#[future(awt)]
	#[with(_denied_action)]
	trust_run_backlog: (Workbench, Value),
) {
	let (wb, visible) = trust_run_backlog;
	let inspection = tokio::time::timeout(
		Duration::from_secs(20),
		wb.call(
			"GET",
			&format!(
				"/api/workbench/versions/{}/1.0.0",
				wb.draft["entry"]["id"].as_str().unwrap()
			),
			Value::Null,
		),
	)
	.await
	.expect("Trust inspection must not wait on its own audit lease");
	assert_eq!(
		inspection["threads"].as_array().unwrap().len(),
		1,
		"inspection: {inspection}"
	);
	assert_eq!(inspection["threads"][0]["thread_id"], visible["id"]);
	assert_eq!(inspection["usage_truncated"], false);
	wb.cleanup().await;
}

#[rstest::fixture]
async fn oversized_agent_tool_workbench(#[future(awt)] workbench: Workbench) -> Workbench {
	let wb = workbench;
	wb.register().await;
	assert_eq!(request(&wb.app,&wb.token,"POST","/api/registry",json!({"id":"oversized-agent-tool","version":"1.0.0","kind":"tool","name":{"en":"Delegate"},"description":{"en":"Fixture"},"schema":{"type":"object","description":"A".repeat(300_000)},"config":{"registry_deployment":wb.f.config.deployment,"provider":"integration.agent@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","narrow":{},"transport":{"transport":"agent","node_id":wb.f.config.deployment,"agent":{"id":wb.draft["entry"]["id"],"version":"1.0.0"}}}})).await.0,200);
	wb
}

#[rstest::rstest]
#[case(false, 200)]
#[case(true, 400)]
#[tokio::test]
async fn creator_prompt_validation_charges_only_bound_agent_tools(
	#[future(awt)] oversized_agent_tool_workbench: Workbench,
	#[case] bound: bool,
	#[case] expected: u16,
) {
	let wb = oversized_agent_tool_workbench;
	let mut entry = wb.draft["entry"].clone();
	// Binding availability is independent of the task_delegate default.
	entry["config"]["bindings"] = if bound {
		json!([{"kind":"tool","target":{"registry_deployment":wb.f.config.deployment,"id":"oversized-agent-tool","version":"1.0.0"},"alias":"plugin_0","narrow":{}}])
	} else {
		json!([])
	};
	entry["config"]["remove_default"] = json!([]);

	entry["version"] = json!("1.0.1");
	let saved = wb
		.call(
			"PUT",
			&wb.path(),
			json!({"expected_revision":1,"entry":entry,"documents":[]}),
		)
		.await;
	let validation = wb
		.call(
			"POST",
			&format!("{}/validate", wb.path()),
			json!({"expected_revision":saved["revision"]}),
		)
		.await;
	assert_eq!(validation["valid"], !bound, "validation: {validation}");
	let (status, body) = request(
		&wb.app,
		&wb.token,
		"POST",
		&format!("{}/register", wb.path()),
		json!({"expected_revision":saved["revision"]}),
	)
	.await;
	assert_eq!(status, expected, "registration: {body}");
	wb.cleanup().await;
}

#[rstest::fixture]
async fn revoked_incident_workbench(
	#[future(awt)] workbench: Workbench,
) -> (Workbench, common::TestApplication, Value) {
	let wb = workbench;
	wb.register().await;
	let incident = wb
		.call(
			"POST",
			&format!(
				"/api/workbench/versions/{}/1.0.0/incidents",
				wb.draft["entry"]["id"].as_str().unwrap()
			),
			json!({"severity":"low","owner":"alice","notes":"Original incident"}),
		)
		.await;
	let authorization = aidash_server::authorization::Authorization {
		pool: wb.f.store.pool.clone(),
	};
	let actor = aidash_server::database::test_root(async |outside| {
		authorization.authenticate(outside, &wb.token).await
	})
	.await
	.unwrap();
	let credential = test_root(async |outside| authorization.credentials(outside, "acme").await)
		.await
		.unwrap()
		.remove(0);
	test_root(async |outside| {
		authorization
			.revoke_credential(outside, "acme", credential.id)
			.await
	})
	.await
	.unwrap();
	// Act: capture this scenario actor after the domain authority mutation.
	let app = captured_actor_application(&wb.f, actor).await;
	(wb, app, incident)
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn incident_mutations_reject_a_revoked_authenticated_actor(
	#[future(awt)] revoked_incident_workbench: (Workbench, common::TestApplication, Value),
	#[case] update: bool,
) {
	let (wb, app, incident) = revoked_incident_workbench;
	let path = if update {
		format!(
			"/api/workbench/incidents/{}",
			incident["id"].as_str().unwrap()
		)
	} else {
		format!(
			"/api/workbench/versions/{}/1.0.0/incidents",
			wb.draft["entry"]["id"].as_str().unwrap()
		)
	};
	let (status, result) = request(&app, &wb.token, if update {"PUT"} else {"POST"}, &path, if update { json!({"expected_revision":1,"severity":"critical","status":"resolved","owner":"alice","notes":"Must not commit"}) } else { json!({"severity":"critical","owner":"alice","notes":"Must not commit"}) }).await;
	assert_eq!(status, 401, "stale incident actor: {result}");
	let observer = test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: wb.f.store.pool.clone(),
		}
		.issue_credential(outside, "acme", "alice", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap()
	.token;
	let (read_status, rows) = request(
		&wb.app,
		&observer,
		"GET",
		&format!(
			"/api/workbench/versions/{}/1.0.0/incidents",
			wb.draft["entry"]["id"].as_str().unwrap()
		),
		Value::Null,
	)
	.await;
	assert_eq!(read_status, 200, "stored incidents: {rows}");
	assert_eq!(rows.as_array().unwrap().len(), 1);
	assert_eq!(rows[0]["notes"], "Original incident");
	assert_eq!(rows[0]["revision"], 1);
	wb.cleanup().await;
}

#[rstest::fixture]
async fn visible_draft_backlog(#[future(awt)] workbench: Workbench) -> Workbench {
	let wb = workbench;
	let timestamp: chrono::DateTime<chrono::Utc> =
		wb.draft["updated_at"].as_str().unwrap().parse().unwrap();
	let query = Query::insert()
		.into_table(Alias::new("agent_drafts"))
		.columns(
			[
				"id",
				"tenant",
				"owner",
				"managed_id",
				"entry",
				"documents",
				"updated_at",
			]
			.map(Alias::new),
		)
		.from_subquery(
			reinhardt::query::Query::select()
				.expr(Expr::cust("$1"))
				.expr(Expr::cust("'acme'"))
				.expr(Expr::cust("'alice'"))
				.expr(Expr::cust("$2"))
				.expr(Expr::cust("$3"))
				.expr(Expr::cust("'[]'::jsonb"))
				.expr(Expr::cust("$4"))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	for _ in 0..101 {
		let id = uuid::Uuid::now_v7();
		let mut entry = wb.draft["entry"].clone();
		entry["id"] = json!(id);
		sqlx::query(&query)
			.bind(id)
			.bind(id.to_string())
			.bind(entry)
			.bind(timestamp)
			.execute(wb.f.store.pool.fixture_driver())
			.await
			.unwrap();
	}
	wb
}

#[rstest::rstest]
#[tokio::test]
async fn draft_pages_reach_older_visible_rows_without_duplicates(
	#[future(awt)] visible_draft_backlog: Workbench,
) {
	let wb = visible_draft_backlog;
	let token = &wb.token;
	let (status, first) =
		request(&wb.app, token, "GET", "/api/workbench/drafts", Value::Null).await;
	assert_eq!(status, 200);
	assert_eq!(first.as_array().unwrap().len(), 100);
	let last = first.as_array().unwrap().last().unwrap();
	let mut next = reqwest::Url::parse("http://fixture/api/workbench/drafts").unwrap();
	next.query_pairs_mut()
		.append_pair("before_updated_at", last["updated_at"].as_str().unwrap())
		.append_pair("before_id", last["id"].as_str().unwrap());
	let (status, second) = request(
		&wb.app,
		token,
		"GET",
		&format!("{}?{}", next.path(), next.query().unwrap()),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "second page: {second}");
	assert_eq!(second.as_array().unwrap().len(), 2);
	assert!(
		second
			.as_array()
			.unwrap()
			.iter()
			.any(|d| d["id"] == wb.draft["id"])
	);
	assert!(
		second.as_array().unwrap().iter().all(|d| !first
			.as_array()
			.unwrap()
			.iter()
			.any(|f| f["id"] == d["id"]))
	);
	for partial in [
		format!(
			"/api/workbench/drafts?before_id={}",
			last["id"].as_str().unwrap()
		),
		format!(
			"/api/workbench/drafts?before_updated_at={}",
			last["updated_at"].as_str().unwrap().replace('+', "%2B")
		),
	] {
		assert_eq!(
			request(&wb.app, token, "GET", &partial, Value::Null)
				.await
				.0,
			400
		);
	}
	wb.cleanup().await;
}

#[rstest::fixture]
async fn shared_transfer_workbench(
	#[default(false)] can_edit: bool,
	#[future(awt)] workbench: Workbench,
) -> (Workbench, String) {
	let wb = workbench;
	wb.call(
		"POST",
		&format!("{}/shares", wb.path()),
		json!({"subject":"bob","can_edit":can_edit,"enabled":true,"include_documents":false}),
	)
	.await;
	let token = common::subject_credential(&wb.f.store, "acme", "bob").await;
	(wb, token)
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn transferring_a_shared_draft_does_not_restore_the_former_owner_share(
	#[case] _can_edit: bool,
	#[future(awt)]
	#[with(_can_edit)]
	shared_transfer_workbench: (Workbench, String),
) {
	let (wb, bob) = shared_transfer_workbench;
	let (status, transferred) = request(
		&wb.app,
		&wb.token,
		"POST",
		&format!("{}/transfer", wb.path()),
		json!({"expected_revision":1,"new_owner":"bob"}),
	)
	.await;
	assert_eq!(status, 200, "transfer: {transferred}");
	let (status, shares) = request(
		&wb.app,
		&bob,
		"GET",
		&format!("{}/shares", wb.path()),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200);
	assert_eq!(shares, json!([]));
	let (status, returned) = request(
		&wb.app,
		&bob,
		"POST",
		&format!("{}/transfer", wb.path()),
		json!({"expected_revision":2,"new_owner":"alice"}),
	)
	.await;
	assert_eq!(status, 200, "return transfer: {returned}");
	assert_eq!(
		request(&wb.app, &bob, "GET", &wb.path(), Value::Null)
			.await
			.0,
		403
	);
	assert_eq!(
		request(
			&wb.app,
			&bob,
			"PUT",
			&wb.path(),
			json!({"expected_revision":3,"entry":wb.draft["entry"],"documents":[]})
		)
		.await
		.0,
		403
	);
	wb.cleanup().await;
}

#[rstest::rstest]
#[case("share")]
#[case("transfer")]
#[case("archive")]
#[case("documents")]
#[tokio::test]
async fn draft_authority_changes_wait_for_a_shared_real_dispatch(
	#[future(awt)]
	#[with(true)]
	model_waiting_for_real_tool: (Workbench, Value),
	#[case] change: &str,
) {
	let (wb, started) = model_waiting_for_real_tool;
	wb.effect_gate.paused.store(true, Ordering::SeqCst);
	wb.model_gate.paused.store(false, Ordering::SeqCst);
	wb.model_gate.release.notify_one();
	tokio::time::timeout(Duration::from_secs(5), wb.effect_gate.arrived.notified())
		.await
		.unwrap();
	let (method, path, body) = match change {
		"share" => (
			"POST",
			format!("{}/shares", wb.path()),
			json!({"subject":"bob","can_edit":true,"enabled":false,"include_documents":false}),
		),
		"transfer" => (
			"POST",
			format!("{}/transfer", wb.path()),
			json!({"expected_revision":1,"new_owner":"bob"}),
		),
		"archive" => (
			"POST",
			format!("{}/archive", wb.path()),
			json!({"expected_revision":1,"archived":true}),
		),
		"documents" => (
			"PUT",
			wb.path(),
			json!({"expected_revision":1,"entry":wb.draft["entry"],"documents":[{"name":"new.txt","media_type":"text/plain","text":"Updated references"}]}),
		),
		_ => unreachable!(),
	};
	let app = wb.app.clone();
	let token = wb.token.clone();
	let mut mutation =
		tokio::spawn(async move { request(&app, &token, method, &path, body).await });
	let early = tokio::time::timeout(Duration::from_millis(200), &mut mutation).await;
	wb.effect_gate.paused.store(false, Ordering::SeqCst);
	wb.effect_gate.release.notify_one();
	let finished_early = early.is_ok();
	let result = match early {
		Ok(result) => result.unwrap(),
		Err(_) => mutation.await.unwrap(),
	};
	let observer = if change == "transfer" { "bob" } else { "alice" };
	let finished = wb.observed_finished(&started, observer).await;
	assert!(
		!finished_early,
		"{change} committed across the real dispatch lease: {result:?}"
	);
	assert_eq!(result.0, 200, "mutation: {result:?}");
	assert_eq!(
		wb.effect_hits.load(Ordering::SeqCst),
		1,
		"session: {finished}"
	);
	assert!(
		matches!(finished["status"].as_str(), Some("blocked" | "failed")),
		"session: {finished}"
	);
	wb.cleanup().await;
}

#[rstest::fixture]
async fn incident_audit_workbench(#[future(awt)] workbench: Workbench) -> (Workbench, Value) {
	let wb = workbench;
	wb.register().await;
	let incident = wb
		.call(
			"POST",
			&format!(
				"/api/workbench/versions/{}/1.0.0/incidents",
				wb.draft["entry"]["id"].as_str().unwrap()
			),
			json!({"severity":"low","owner":"alice","notes":"Initial"}),
		)
		.await;
	assert_eq!(request(&wb.app,&common::administrator_token(&wb.f.store.pool).await,"POST","/api/authorization/acme",json!({"expected_revision":1,"bundle":{"tenant":"acme","subjects":{"alice":{"kind":"user"},"bob":{"kind":"user"}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},{"id":"hidden-incident","effect":"deny","subjects":{"any":true},"actions":["agent_incident.read"],"resources":{"kinds":["agent_incident"]},"condition":{"op":"eq","left":{"source":"resource","path":"/owner"},"right":{"source":"literal","value":"bob"}}}]}})).await.0,200);
	(wb, incident)
}

#[rstest::rstest]
#[tokio::test]
async fn audit_rechecks_incident_visibility_before_returning_event_history(
	#[future(awt)] incident_audit_workbench: (Workbench, Value),
) {
	let (wb, incident) = incident_audit_workbench;
	let id: uuid::Uuid = incident["id"].as_str().unwrap().parse().unwrap();
	let mut change = wb.f.store.pool.fixture_driver().begin().await.unwrap();
	{
		let query_bind_1 = id;
		sqlx::query(
			&Query::update()
				.table(Alias::new("agent_incidents"))
				.value_expr(Alias::new("owner"), Expr::cust("'bob'"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(query_bind_1.to_owned())))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *change)
		.await
	}
	.unwrap();
	{
		let query_bind_1 = id;
		let query_bind_2 = json!({"private":"hidden after owner change"});
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("agent_incident_events"))
				.columns(["incident_id", "actor", "change", "tenant"].map(Alias::new))
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(Expr::value(query_bind_1.to_owned()))
						.expr(Expr::cust("'bob'"))
						.expr(Expr::value(query_bind_2.to_owned()))
						.expr(Expr::cust("'acme'"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *change)
		.await
	}
	.unwrap();
	let app = wb.app.clone();
	let token = wb.token.clone();
	let path = format!(
		"/api/workbench/versions/{}/1.0.0/audit",
		wb.draft["entry"]["id"].as_str().unwrap()
	);
	let mut audit =
		tokio::spawn(async move { request(&app, &token, "GET", &path, Value::Null).await });
	let early = tokio::time::timeout(Duration::from_millis(200), &mut audit).await;
	change.commit().await.unwrap();
	assert!(
		early.is_err(),
		"audit did not hold the incident visibility boundary: {early:?}"
	);
	let (status, page) = audit.await.unwrap();
	assert_eq!(status, 200, "audit: {page}");
	assert!(
		page["items"]
			.as_array()
			.unwrap()
			.iter()
			.all(|item| item["source"] != "incident"),
		"audit: {page}"
	);
	wb.cleanup().await;
}

#[rstest::fixture]
async fn registered_document_workbench(
	#[default("replace")] change: &str,
	#[future(awt)] workbench: Workbench,
) -> Workbench {
	let mut wb = workbench;
	let documents = if change == "add" {
		json!([])
	} else {
		json!([{"name":"notes.txt","media_type":"text/plain","text":"Original references"}])
	};
	wb.draft = wb
		.call(
			"PUT",
			&wb.path(),
			json!({"expected_revision":1,"entry":wb.draft["entry"],"documents":documents}),
		)
		.await;
	wb.call(
		"POST",
		&format!("{}/register", wb.path()),
		json!({"expected_revision":2}),
	)
	.await;
	let documents = if change == "remove" {
		json!([])
	} else if change == "unchanged" {
		documents
	} else {
		json!([{"name":"notes.txt","media_type":"text/plain","text":"Updated references"}])
	};
	wb.draft = wb
		.call(
			"PUT",
			&wb.path(),
			json!({"expected_revision":2,"entry":wb.draft["entry"],"documents":documents}),
		)
		.await;
	wb
}

#[rstest::rstest]
#[case("add")]
#[case("replace")]
#[case("remove")]
#[case("unchanged")]
#[tokio::test]
async fn version_history_compares_registered_knowledge_to_current_saved_documents(
	#[case] change: &str,
	#[future(awt)]
	#[with(change)]
	registered_document_workbench: Workbench,
) {
	use aidash_domain::registry::{ReferenceDocument, knowledge};
	let wb = registered_document_workbench;
	let versions = wb
		.call("GET", &format!("{}/versions", wb.path()), Value::Null)
		.await;
	// The digest covers the documents' canonical form (#1168), not the raw draft.
	let expected = if change == "remove" {
		Value::Null
	} else {
		let documents: Vec<ReferenceDocument> =
			serde_json::from_value(wb.draft["documents"].clone()).unwrap();
		let (canonical, _) = knowledge::canonical_documents(&documents).unwrap();
		json!(knowledge::digest(&serde_json::to_value(canonical).unwrap()))
	};
	assert_eq!(versions[0]["draft_knowledge_digest"], expected);
	assert_eq!(
		versions[0]["registered_knowledge_digest"] == expected,
		change == "unchanged"
	);
	wb.cleanup().await;
}

// Model an HTTP request admitted just before revocation. These native endpoints
// must recheck the captured actor at the mutation boundary, independently of admission.
struct CapturedActor(Actor);
#[async_trait::async_trait]
impl Middleware for CapturedActor {
	async fn process(&self, request: Request, next: Arc<dyn Handler>) -> ViewResult<Response> {
		request.extensions.insert(self.0.clone());
		next.handle(request).await
	}
}
async fn captured_actor_application(runtime: &Federation, actor: Actor) -> common::TestApplication {
	use aidash_server::apps::registry::workbench::views::{drafts, incident};
	common::application_with(runtime.clone(), |_| {
		ServerRouter::new()
			.endpoint(drafts::save)
			.endpoint(incident::create)
			.endpoint(incident::update)
			.with_middleware(CapturedActor(actor.clone()))
	})
	.await
}

use reinhardt::query::QueryStatementBuilder;

use reinhardt::query::ExprTrait;

mod browser_authority;

use reinhardt::query::SimpleExpr;

#[derive(Clone)]
struct WorkbenchState {
	responses: Arc<Mutex<VecDeque<Value>>>,
	hits: Arc<AtomicUsize>,
	model_gate: Arc<ModelGate>,
	effect_gate: Arc<ModelGate>,
	effect_hits: Arc<AtomicUsize>,
	effect_reply_invalid: Arc<AtomicBool>,
}
#[fixture]
fn workbench_state() -> WorkbenchState {
	let responses = Arc::new(Mutex::new(VecDeque::from([
		json!({"choices":[{"finish_reason":"stop","message":{"content":"Complete"}}],"usage":{"prompt_tokens":30,"completion_tokens":5}}),
	])));
	let hits = Arc::new(AtomicUsize::new(0));
	let model_gate = Arc::new(ModelGate::default());
	let effect_gate = Arc::new(ModelGate::default());
	let effect_hits = Arc::new(AtomicUsize::new(0));
	let effect_reply_invalid = Arc::new(AtomicBool::new(false));
	WorkbenchState {
		responses,
		hits,
		model_gate,
		effect_gate,
		effect_hits,
		effect_reply_invalid,
	}
}
#[fixture]
fn workbench_router(#[from(workbench_state)] state: WorkbenchState) -> Arc<Router> {
	let gate = state.model_gate.clone();
	let dispatch_gate = state.effect_gate.clone();
	let effects = state.effect_hits.clone();
	let corrupt_reply = state.effect_reply_invalid.clone();
	let queue = state.responses.clone();
	let count = state.hits.clone();
	Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/v1/chat/completions",
				http::Method::POST,
				reply(move |_request: reinhardt::Request| {
					let queue = queue.clone();
					let count = count.clone();
					let gate = gate.clone();
					async move {
						count.fetch_add(1, Ordering::SeqCst);
						let mut queue = queue.lock().await;
						let result = if queue.len() > 1 {
							queue.pop_front().unwrap()
						} else {
							queue.front().unwrap().clone()
						};
						drop(queue);
						if gate.paused.load(Ordering::SeqCst) {
							gate.arrived.notify_one();
							gate.release.notified().await;
						}
						reinhardt::Response::ok().with_json(&result).unwrap()
					}
				}),
			)
			.route(
				"/test-effect",
				http::Method::POST,
				reply(move |_request: reinhardt::Request| {
					let effects = effects.clone();
					let corrupt_reply = corrupt_reply.clone();
					let gate = dispatch_gate.clone();
					async move {
						effects.fetch_add(1, Ordering::SeqCst);
						if gate.paused.load(Ordering::SeqCst) {
							gate.arrived.notify_one();
							gate.release.notified().await;
						}
						if corrupt_reply.load(Ordering::SeqCst) {
							reinhardt::Response::ok()
								.with_body("{")
								.with_header("Content-Type", "text/plain; charset=utf-8")
						} else {
							reinhardt::Response::ok()
								.with_json(&json!({"ok":true}))
								.unwrap()
						}
					}
				}),
			)
			.into_server_router(),
	)
}
struct WorkbenchProvider {
	state: WorkbenchState,
	server: reinhardt::test::fixtures::server::TestServerGuard,
}
#[fixture]
async fn provider(
	workbench_state: WorkbenchState,
	#[from(workbench_router)]
	#[with(workbench_state.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream::upstream)]
	#[with(_router.clone())]
	server: reinhardt::test::fixtures::server::TestServerGuard,
) -> WorkbenchProvider {
	WorkbenchProvider {
		state: workbench_state,
		server,
	}
}

#[rstest::rstest]
#[case::permitted_origin("{endpoint}/test-effect", 200)]
#[case::private_address("https://10.0.0.7/test-effect", 400)]
#[case::loopback_without_permission("http://127.0.0.2:9/test-effect", 400)]
#[tokio::test]
async fn a_tenant_writes_its_test_profiles_for_endpoints_the_deployment_lets_it_reach(
	#[future(awt)] workbench: Workbench,
	#[case] endpoint: &str,
	#[case] expected: u16,
) {
	let wb = workbench;
	let endpoint = endpoint.replace("{endpoint}", &wb.endpoint);
	let body = json!({"expected_revision":0,"enabled":true,"rules":[{"tool":{"id":"fixture-tool","version":"1.0.0"},"endpoint":endpoint,"read_only_verified":true,"allowed_actions":["read"],"allowed_resources":["sandbox"]}]});
	let (status, profile) = request(
		&wb.app,
		&wb.token,
		"PUT",
		"/api/workbench/test-profiles/acme/sandbox",
		body.clone(),
	)
	.await;
	assert_eq!(status, expected, "{profile}");
	let (status, profiles) = request(
		&wb.app,
		&wb.token,
		"GET",
		"/api/workbench/test-profiles/acme",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{profiles}");
	assert_eq!(
		profiles.as_array().unwrap().len(),
		usize::from(expected == 200),
		"the writer reads the profile with its rules: {profiles}"
	);
	let (status, _) = request(
		&wb.app,
		&wb.token,
		"PUT",
		"/api/workbench/test-profiles/other/sandbox",
		body,
	)
	.await;
	assert_eq!(status, 403, "another Tenant's profile");
	wb.cleanup().await;
}

/// The HTTP admission persists the listed tools into its original reserved database slot.
#[rstest::rstest]
#[tokio::test]
async fn plugin_listing_completes_the_same_reserved_workbench_session(
	#[future(awt)] workbench: Workbench,
) {
	use aidash_domain::agent_plugin::{self, AgentPluginRef, PluginFile};
	let mut wb = workbench;
	let mcp = mcp::FakeMcp::new(vec![mcp::tool("lookup")]);
	let server = upstream::upstream(Arc::new(
		mcp.routes(reinhardt::test::stub::StubRouter::new())
			.into_server_router(),
	))
	.await;
	let endpoint = format!("{}{}", server.url, mcp::PATH);
	wb.f.store.keyless.permit_origin_of(&endpoint).unwrap();
	let file = |path: &str, value: Value| PluginFile {
		path: path.into(),
		bytes: value.to_string().into_bytes(),
	};
	let files = vec![
		file(
			"plugin.json",
			json!({"$schema":agent_plugin::PLUGIN_SCHEMA,"name":"listing-fixture","version":"1.0.0"}),
		),
		file(
			"mcp.json",
			json!({"$schema":agent_plugin::MCP_SCHEMA,"mcpServers":{"docs":{"type":"streamable-http","url":endpoint}}}),
		),
	];
	let loaded = agent_plugin::load(&files).unwrap();
	let source =
		"https://github.com/acme/listing-fixture/tree/0123456789abcdef0123456789abcdef01234567";
	let reference = AgentPluginRef::of(&loaded, source);
	let mut tx =
		wb.f.store
			.pool
			.begin(&aidash_application::tenancy::TenancyScope::Tenant(
				"acme".to_owned().try_into().unwrap(),
			))
			.await
			.unwrap();
	aidash_server::apps::registry::repositories::agent_plugins::insert(
		&mut *tx,
		source,
		&loaded,
		&files,
		&[],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut entry = wb.draft["entry"].clone();
	entry["config"]["agent_plugins"] = json!([reference]);
	wb.draft = wb
		.call(
			"PUT",
			&wb.path(),
			json!({"expected_revision":1,"entry":entry,"documents":[]}),
		)
		.await;
	wb.responses.lock().await.push_back(json!({"choices":[{"finish_reason":"stop","message":{"content":"Complete"}}],"usage":{"prompt_tokens":30,"completion_tokens":5}}));
	let session = wb
		.finished(json!({"expected_revision":2,"message":"List the remote fixture"}))
		.await;
	assert_eq!(session["status"], "completed", "{session}");
	assert_eq!(
		session["scenario"]["plugin_tools"]["servers"][0]["tools"][0]["name"],
		"lookup"
	);
	assert_eq!(mcp.requests("tools/list").len(), 1);
	assert!(mcp.calls().is_empty());
	let sessions = wb
		.call("GET", &format!("{}/tests", wb.path()), Value::Null)
		.await;
	assert_eq!(
		sessions.as_array().unwrap().len(),
		1,
		"listing must complete the reserved slot, not insert another"
	);
	assert_eq!(sessions[0]["id"], session["id"]);
	drop(server);
	wb.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn recent_workbench_activity_preserves_an_old_sessions_running_slot(
	#[future(awt)] workbench: Workbench,
) {
	let wb = workbench;
	wb.model_gate.paused.store(true, Ordering::SeqCst);
	let session = wb
		.call(
			"POST",
			&format!("{}/tests", wb.path()),
			json!({"expected_revision":1,"message":"Keep the session in flight"}),
		)
		.await;
	tokio::time::timeout(Duration::from_secs(5), wb.model_gate.arrived.notified())
		.await
		.expect("the model request must still be in flight");
	let id: uuid::Uuid = serde_json::from_value(session["id"].clone()).unwrap();
	sqlx::query(
		&Query::update()
			.table(Alias::new("agent_test_sessions"))
			.value_expr(
				Alias::new("created_at"),
				Expr::value(chrono::Utc::now() - chrono::Duration::days(1)),
			)
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(wb.f.store.pool.fixture_driver())
	.await
	.unwrap();
	aidash_server::database::test_root(async |outside| {
		aidash_server::workbench::purge_expired(outside, &wb.f.store.pool).await
	})
	.await
	.unwrap();
	let retained: (String, Option<uuid::Uuid>) = sqlx::query_as(
		&Query::select()
			.columns([Alias::new("status"), Alias::new("active_slot")])
			.from(Alias::new("agent_test_sessions"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(wb.f.store.pool.fixture_driver())
	.await
	.unwrap();
	wb.model_gate.paused.store(false, Ordering::SeqCst);
	wb.model_gate.release.notify_one();
	let finished = wb.observed_finished(&session, "alice").await;
	let draft_id: uuid::Uuid = serde_json::from_value(wb.draft["id"].clone()).unwrap();
	wb.cleanup().await;
	assert_eq!(retained, ("running".into(), Some(draft_id)));
	assert_eq!(finished["status"], "completed", "{finished}");
}

/// A Deployment Administrator, by shared bearer or browser context, and a
/// Subject of another Tenant hold no authority over a Tenant's Workbench
/// records, incidents, audit, reports, Test Profiles or Test Limits (#484).
#[rstest::rstest]
#[tokio::test]
async fn deployment_and_other_tenant_authority_never_reaches_a_tenants_workbench_records(
	#[future(awt)] workbench: Workbench,
) {
	// Arrange: a registered version with one incident, and a second Tenant.
	let wb = workbench;
	wb.register().await;
	let version = format!(
		"/api/workbench/versions/{}/1.0.0",
		wb.draft["entry"]["id"].as_str().unwrap()
	);
	let incidents = format!("{version}/incidents");
	let incident = wb
		.call(
			"POST",
			&incidents,
			json!({"severity":"medium","owner":"alice","notes":"Tenant incident"}),
		)
		.await;
	let incident_path = format!(
		"/api/workbench/incidents/{}",
		incident["id"].as_str().unwrap()
	);
	let profile = "/api/workbench/test-profiles/acme/administrator";
	let limits = "/api/workbench/test-limits/acme";
	let current = wb.call("GET", limits, Value::Null).await;
	common::tenant_root(&wb.f, "other").await;
	assert_eq!(request(&wb.app, &common::administrator_token(&wb.f.store.pool).await, "POST", "/api/authorization/other", json!({"expected_revision":0,"bundle":{"tenant":"other","subjects":{"bob":{"kind":"user"}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]}})).await.0, 200);
	let bob = common::subject_credential(&wb.f.store, "other", "bob").await;
	let browser = common::BrowserAdministrator::new(&wb.f).await;
	let mut changed = current["limits"].clone();
	changed["max_concurrent"] = json!(7);
	let routes = [
		("GET", incidents.clone(), Value::Null),
		(
			"POST",
			incidents.clone(),
			json!({"severity":"high","owner":"alice","notes":"Forged incident"}),
		),
		("GET", incident_path.clone(), Value::Null),
		("GET", format!("{incident_path}/events"), Value::Null),
		("GET", format!("{version}/audit"), Value::Null),
		("GET", version.clone(), Value::Null),
		("POST", format!("{version}/permissions"), json!({})),
		("GET", format!("{version}/report"), Value::Null),
		(
			"GET",
			"/api/workbench/test-profiles/acme".into(),
			Value::Null,
		),
		(
			"PUT",
			profile.into(),
			json!({"expected_revision":0,"enabled":true,"rules":[]}),
		),
		("GET", limits.into(), Value::Null),
		("PUT", limits.into(), changed),
	];

	// Act and Assert: each outsider is refused on every route.
	for (method, path, body) in &routes {
		// A refusal may carry no JSON body, so read the status and any text.
		let mut probe = wb
			.app
			.api_http
			.request(method.parse().unwrap(), path)
			.header(
				"Authorization",
				format!(
					"Bearer {}",
					common::administrator_token(&wb.f.store.pool).await
				),
			);
		if matches!(*method, "POST" | "PUT") {
			probe = probe.json(body);
		}
		let reply = probe.send().await.unwrap();
		assert_eq!(
			reply.status_code(),
			403,
			"bearer administrator {method} {path}: {}",
			String::from_utf8_lossy(reply.body())
		);
		let (status, response) = browser.send(method, path, body.clone()).await;
		assert_eq!(
			status, 403,
			"browser administrator {method} {path}: {response}"
		);
		let mut probe = wb
			.app
			.api_http
			.request(method.parse().unwrap(), path)
			.header("Authorization", format!("Bearer {bob}"));
		if matches!(*method, "POST" | "PUT") {
			probe = probe.json(body);
		}
		let reply = probe.send().await.unwrap();
		let (status, response) = (
			reply.status_code(),
			String::from_utf8_lossy(reply.body()).into_owned(),
		);
		assert!(
			matches!(status, 400 | 403 | 404 | 422)
				|| (status == 200 && !response.contains("Tenant incident")),
			"other Tenant {method} {path}: {status} {response}"
		);
	}

	// Assert: nothing changed, and the Tenant's own Subject still works.
	let listed = wb.call("GET", &incidents, Value::Null).await;
	assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
	assert_eq!(wb.call("GET", limits, Value::Null).await, current);
	let profiles = wb
		.call("GET", "/api/workbench/test-profiles/acme", Value::Null)
		.await;
	assert!(
		!profiles.to_string().contains("administrator"),
		"the administrator wrote no profile: {profiles}"
	);
	wb.call("GET", &format!("{version}/audit"), Value::Null)
		.await;
	wb.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deferred_sandbox_replays_loads_only_between_model_requests(
	#[future(awt)] workbench: Workbench,
) {
	let wb = workbench;
	let mut entry = wb.draft["entry"].clone();
	entry["config"]["exposure"] = json!({"version":"deferred@1"});
	wb.call(
		"PUT",
		&wb.path(),
		json!({"expected_revision":1,"entry":entry,"documents":[]}),
	)
	.await;
	let path = "/api/workbench/test-limits/acme";
	let current = wb.call("GET", path, Value::Null).await;
	let mut limits = current["limits"].clone();
	for field in ["max_input_bytes", "max_steps"] {
		limits[field] = current["ceilings"][field].clone();
	}
	wb.call("PUT", path, limits).await;

	let call = |id: &str, name: &str, args: Value| json!({"id":id,"type":"function","function":{"name":name,"arguments":args.to_string()}});
	let calls = |batch: Vec<Value>| json!({"choices":[{"finish_reason":"tool_calls","message":{"content":"","tool_calls":batch}}],"usage":{"prompt_tokens":30,"completion_tokens":5}});
	let end = json!({"choices":[{"finish_reason":"stop","message":{"content":"Done"}}],"usage":{"prompt_tokens":30,"completion_tokens":5}});
	let mut input = json!({"expected_revision":2,"message":"Inspect the available tools","fixtures":{"plugin_0":{"status":"success","response":{"ok":true}}}});
	*wb.responses.lock().await = VecDeque::from([
		calls(vec![
			call("search", "capability_search", json!({"query":"plugin_0"})),
			call(
				"describe",
				"capability_describe",
				json!({"alias":"plugin_0"}),
			),
			call(
				"stale",
				"capability_load",
				json!({"alias":"plugin_0","digest":"stale"}),
			),
			call("early", "plugin_0", json!({})),
		]),
		end.clone(),
	]);
	let discovery = wb.finished(input.clone()).await;
	assert_eq!(discovery["status"], "completed", "{discovery}");
	let evidence = &discovery["tool_calls"];
	let found = evidence[0]["result"]["results"]
		.as_array()
		.unwrap()
		.iter()
		.find(|row| row["alias"] == "plugin_0")
		.unwrap();
	assert_eq!(found["loaded"], false);
	let digest = evidence[1]["result"]["digest"].as_str().unwrap();
	assert_eq!(found["digest"], digest);
	assert_eq!(evidence[2]["result"]["error"]["code"], "capability_changed");
	assert_eq!(
		evidence[3]["result"]["error"]["code"],
		"capability_not_loaded"
	);

	input["continue_from"] = discovery["id"].clone();
	input["message"] = json!("Load the described tool");
	*wb.responses.lock().await = VecDeque::from([
		calls(vec![
			call(
				"load",
				"capability_load",
				json!({"alias":"plugin_0","digest":digest}),
			),
			call("same", "plugin_0", json!({})),
		]),
		end.clone(),
	]);
	let loaded = wb.finished(input.clone()).await;
	assert_eq!(loaded["status"], "completed", "{loaded}");
	assert_eq!(loaded["tool_calls"][0]["result"]["status"], "loaded");
	assert_eq!(
		loaded["tool_calls"][1]["result"]["error"]["code"],
		"capability_not_loaded_yet"
	);

	input["continue_from"] = loaded["id"].clone();
	input["message"] = json!("Use the loaded tool across turns");
	*wb.responses.lock().await = VecDeque::from([
		calls(vec![call("use", "plugin_0", json!({}))]),
		calls(vec![call("still-loaded", "plugin_0", json!({}))]),
		end,
	]);
	let next = wb.finished(input.clone()).await;
	assert_eq!(next["status"], "completed", "{next}");
	assert_eq!(next["tool_calls"][0]["outcome"], "simulated");
	assert_eq!(next["tool_calls"][1]["outcome"], "simulated");

	input["continue_from"] = next["id"].clone();
	input["message"] = json!("Calling retired capability_unload is refused as unbound");
	*wb.responses.lock().await = VecDeque::from([calls(vec![call(
		"retired",
		"capability_unload",
		json!({"alias":"plugin_0"}),
	)])]);
	let retired = wb.finished(input).await;
	assert_eq!(retired["status"], "blocked", "{retired}");
	assert_eq!(retired["tool_calls"][0]["outcome"], "denied");
	wb.cleanup().await;
}
