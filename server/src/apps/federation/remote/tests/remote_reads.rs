#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use http::Method;
#[path = "../../../execution/tests/support/fixtures.rs"]
mod common;
use aidash_server::harness::Harness;
use common::upstream_fixtures;
use common::*;
use futures_util::StreamExt;
use reinhardt::ServerRouter as Router;
use serde_json::{Value, json};
use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};
use upstream_fixtures::reply;

#[rstest::rstest]
#[tokio::test]
async fn worker_remote_discovery_dependencies_survive_restart_and_hide_revoked_journals(
	#[future(awt)]
	#[from(common::native_application)]
	source: common::ApplicationFixture,
	#[future(awt)]
	#[from(common::native_peer)]
	#[with("aidash://remote-journal")]
	destination: common::PeerFixture,
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(remote_model)]
	#[with(calls.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream_fixtures::upstream)]
	#[with(_router.clone())]
	model_server: reinhardt::test::fixtures::server::TestServerGuard,
) {
	let (a, a_url, a_schema) = source.runtime.parts();
	let (b, b_url, b_schema) = destination.runtime.parts();
	let a_app = source.application;
	let b_app = destination.application;
	let endpoint = model_server.url.clone();
	let (a_policy, token, task) = bootstrap(&a, &a_app, &endpoint).await;
	let (b_policy, b_token, _) = bootstrap(&b, &b_app, "http://localhost:1").await;
	let mut entry = aidash_server::database::test_root(async |outside| {
		b.registry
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
	entry.id = "remote-only".into();
	entry.binding_normalization = None;
	entry
		.description
		.insert("en".into(), "remote-private-metadata".into());
	aidash_server::database::test_root(async |outside| {
		b.registry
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
		request(
			&b_app,
			&b_token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"remote-only","version":"1.0.0"},"expected_revision":0,"enabled":true})
		)
		.await
		.0,
		200
	);
	common::register_sender_only((&b, &b_app, "acme"), (&a, "acme")).await;
	let issued = common::issued_credential(&b.store, "acme", "alice").await;
	let b_node = common::default_node(&b.store, "acme").await;
	let a_node = common::default_node(&a.store, "acme").await;
	assert_eq!(common::set_peer_mapping(&b, "acme", "alice", json!({"node":b_node.node,"source_node":a_node,"source_subject":"alice","credential_id":issued["credential"]["id"],"expected_revision":0,"enabled":true})).await.0,200);
	common::register_default_node((&a, &a_app, "acme"), (&b, "acme")).await;
	assert_eq!(
		request(
			&a_app,
			&token,
			"POST",
			&format!("/api/tasks/{task}/claim"),
			json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}})
		)
		.await
		.0,
		200
	);
	let worker = Harness {
		federation: a.clone(),
	};
	tokio::time::timeout(std::time::Duration::from_secs(20), async {
		loop {
			worker.worker_once().await.unwrap();
			let count: i64 = sqlx::query_scalar(
				&reinhardt::query::Query::select()
					.expr(reinhardt::query::Expr::cust("COUNT(*)"))
					.from(reinhardt::query::Alias::new(
						"authorization_run_remote_reads",
					))
					.and_where(reinhardt::query::Expr::cust("entry_id = 'remote-only'"))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.fetch_one(a.store.pool.fixture_driver())
			.await
			.unwrap();
			if count == 1 {
				break;
			}
		}
	})
	.await
	.unwrap();
	assert_eq!(calls.load(Ordering::SeqCst), 1);
	let run = aidash_server::database::test_root(async |outside| {
		a.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	let path = format!("/api/executions/{}", run.id);
	assert_eq!(
		request(&a_app, &token, "GET", &path, Value::Null).await.0,
		200
	);
	// A misconfigured/replaced peer must not substitute different metadata under
	// an already copied id/version. Simulate that otherwise forbidden mutation.
	let original = serde_json::to_value(
		aidash_server::database::test_root(async |outside| {
			b.registry
				.get(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					"remote-only",
					"1.0.0",
				)
				.await
		})
		.await
		.unwrap(),
	)
	.unwrap();
	let mut altered = original.clone();
	altered["description"]["en"] = json!("substituted metadata");
	{
		let query_bind_1 = altered;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("registry"))
				.value_expr(
					reinhardt::query::Alias::new("metadata"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					),
				)
				.and_where(reinhardt::query::Expr::cust("id = 'remote-only'"))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(
		request(&a_app, &token, "GET", &path, Value::Null).await.0,
		403
	);
	{
		let query_bind_1 = original;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("registry"))
				.value_expr(
					reinhardt::query::Alias::new("metadata"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					),
				)
				.and_where(reinhardt::query::Expr::cust("id = 'remote-only'"))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(b.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(
		request(&a_app, &token, "GET", &path, Value::Null).await.0,
		200
	);

	// Reading needs `registry.read` at each end and nothing else. Denying `agent.execute`
	// independently at each end leaves the journal readable, since it is a permission to use
	// (#769); denying `registry.read` hides it.
	for (action, hidden) in [("agent.execute", false), ("registry.read", true)] {
		for (node, original, resource) in [
			(
				&a,
				&a_policy,
				aidash_domain::agent_subject(&b_node.to_string(), "remote-only", "1.0.0"),
			),
			(&b, &b_policy, "remote-only".to_owned()),
		] {
			let mut denied = original.clone();
			denied["policies"].as_array_mut().unwrap().push(json!({"id":"deny-remote","effect":"deny","subjects":{"ids":["alice"]},"actions":[action],"resources":{"kinds":["agent"],"ids":[resource]}}));
			common::replace_policy(&node.store, "acme", denied).await;
			assert_eq!(
				request(&a_app, &token, "GET", &path, Value::Null).await.0,
				if hidden { 403 } else { 200 },
				"{action}"
			);
			common::replace_policy(&node.store, "acme", original.clone()).await;
			assert_eq!(
				request(&a_app, &token, "GET", &path, Value::Null).await.0,
				200
			);
		}
	}

	// The Run only listed the Agent. Withdrawing its approval on the other Deployment stops what
	// uses it, not this Run, and hides nothing: the other Deployment no longer looks at approvals.
	assert_eq!(
		request(
			&b_app,
			&b_token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"remote-only","version":"1.0.0"},"expected_revision":1,"enabled":false})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		request(&a_app, &token, "GET", &path, Value::Null).await.0,
		200
	);
	// A restarted worker uses fresh pools and rechecks the persisted dependency. The Run does
	// not pause: it goes on to its next model call and completes.
	let restarted = Harness {
		federation: a.for_workers().await.unwrap(),
	};
	for _ in 0..12 {
		restarted.worker_once().await.unwrap();
		if aidash_server::database::test_root(async |outside| {
			a.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap()
		.phase()
		.as_str() == "COMPLETED"
		{
			break;
		}
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| a
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
	assert_eq!(
		request(
			&b_app,
			&b_token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"remote-only","version":"1.0.0"},"expected_revision":2,"enabled":true})
		)
		.await
		.0,
		200
	);
	assert_eq!(calls.load(Ordering::SeqCst), 2);
	let (status, journal) = request(&a_app, &token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200);
	assert!(journal.to_string().contains("remote-private-metadata"));
	let stream_response = a_app
		.streaming_http
		.clone()
		.request(
			Method::GET,
			a_app.url(format!("/api/events/stream?thread_id={}", run.thread_id)),
		)
		.header("authorization", format!("Bearer {token}"))
		.send()
		.await
		.unwrap();
	assert_eq!(stream_response.status(), 200);
	assert_eq!(
		stream_response.headers()["content-type"],
		"text/event-stream"
	);
	let mut stream = stream_response.bytes_stream();
	tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();

	assert_eq!(
		common::BrowserMapping::new(&b, "acme", "alice")
			.await
			.send(
				"POST",
				&format!(
					"/api/authorization/acme/credentials/{}/revoke",
					issued["credential"]["id"].as_str().unwrap()
				),
				json!({})
			)
			.await
			.0,
		200
	);
	assert_eq!(
		request(&a_app, &token, "GET", &path, Value::Null).await.0,
		403
	);
	assert_eq!(
		request(
			&a_app,
			&token,
			"POST",
			&format!("/api/threads/{}/channel-messages", run.thread_id),
			json!({"content":"public-stream-tail","idempotency_key":uuid::Uuid::new_v4()})
		)
		.await
		.0,
		200
	);
	tokio::time::timeout(std::time::Duration::from_secs(20), async {
		loop {
			let chunk = stream.next().await.unwrap().unwrap();
			let frame = String::from_utf8_lossy(&chunk);
			assert!(
				!frame.contains("remote-private-metadata")
					&& !frame.contains("remote-derived-result"),
				"revoked buffered event escaped"
			);
			if frame.contains("public-stream-tail") {
				break;
			}
		}
	})
	.await
	.unwrap();
	drop(stream);
	let (status, state) = request(&a_app, &token, "GET", "/api/state", Value::Null).await;
	assert_eq!(status, 200);
	assert!(!state.to_string().contains("remote-private-metadata"));
	let leaking: Vec<_> = state
		.as_object()
		.unwrap()
		.iter()
		.filter(|(_, value)| value.to_string().contains("remote-derived-result"))
		.map(|(key, _)| key)
		.collect();
	assert!(
		leaking.is_empty(),
		"derived output remains in {leaking:?}; event kinds {:?}",
		state["events"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|event| event.to_string().contains("remote-derived-result"))
			.map(|event| &event["kind"])
			.collect::<Vec<_>>()
	);
	restarted.federation.store.pool.close().await;
	restarted.federation.store.control_pool.close().await;
	drop(b_app);
	drop(model_server);
	cleanup(a, &a_url, &a_schema).await;
	cleanup(b, &b_url, &b_schema).await;
}

use reinhardt::query::QueryStatementBuilder as _;

use reinhardt::query::SimpleExpr;

use reinhardt::query::Expr;

#[rstest::fixture]
fn remote_model(#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let body = request.json::<Value>().unwrap();
        let calls=calls.clone(); async move {
            let message=if calls.fetch_add(1,Ordering::SeqCst)==0 {
                json!({"role":"assistant","content":null,"tool_calls":[{"id":"discover","type":"function","function":{"name":"agent_discover","arguments":"{}"}}]})
            } else {
                assert!(body.to_string().contains("remote-private-metadata"));
                json!({"role":"assistant","content":"remote-derived-result"})
            };
            let reason=if message.get("tool_calls").is_some(){"tool_calls"}else{"stop"};
            reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":reason,"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
        }
    })).into_server_router())
}
