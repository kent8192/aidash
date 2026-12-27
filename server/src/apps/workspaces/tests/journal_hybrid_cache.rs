//! #1671 E2E: cross-process Subnode Journal HybridCache reuse (API <-> Worker HTTP + Harness + Redis).
#![recursion_limit = "256"]
#![allow(clippy::disallowed_methods)]

#[path = "../../execution/tests/support/fixtures.rs"]
mod common;

use aidash_domain::{RunPhase, nodes::NodeAddress};
use aidash_server::{cache::JournalCache, federation::Federation, harness::Harness};
use reinhardt::Injectable;
use reinhardt::test::fixtures::server::TestServerGuard;
use reinhardt::test::stub::StubRouter;
use reinhardt::test::testcontainers::{
	ContainerAsync, GenericImage,
	core::{IntoContainerPort, WaitFor},
	runners::AsyncRunner,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

fn provider_reply(message: Value) -> reinhardt::Response {
	let finish = if message["tool_calls"].is_array() {
		"tool_calls"
	} else {
		"stop"
	};
	reinhardt::Response::ok()
		.with_json(&json!({
			"choices": [{"index": 0, "finish_reason": finish, "message": message}],
			"usage": {"prompt_tokens": 12, "completion_tokens": 5}
		}))
		.unwrap()
}

fn call(name: &str, args: Value) -> Value {
	json!({
		"role": "assistant",
		"content": null,
		"tool_calls": [{
			"id": Uuid::new_v4().to_string(),
			"type": "function",
			"function": {"name": name, "arguments": args.to_string()}
		}]
	})
}

fn say(text: &str) -> Value {
	json!({"role": "assistant", "content": text})
}

fn worker_topology() -> Value {
	json!({
		"participants": [
			{"id": "worker", "agent": "research@1.0.0", "why": "Standard task participant"}
		],
		"threads": [],
		"entry_points": ["worker"],
		"exit_points": ["worker"],
		"why_entry_exit": "Single worker"
	})
}

async fn start_redis() -> (ContainerAsync<GenericImage>, String) {
	let container = GenericImage::new("redis", "8.0.0")
		.with_exposed_port(6379.tcp())
		.with_wait_for(WaitFor::message_on_stdout("Ready to accept connections"))
		.start()
		.await
		.expect("start local redis:8.0.0 container");
	let port = container
		.get_host_port_ipv4(6379)
		.await
		.expect("redis host port");
	(container, format!("redis://127.0.0.1:{port}"))
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn api_and_worker_share_subnode_journal_via_redis_and_enforce_independent_authority(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	std::thread::Builder::new()
		.stack_size(16 * 1024 * 1024)
		.spawn(move || {
			tokio::runtime::Builder::new_multi_thread()
				.worker_threads(4)
				.thread_stack_size(16 * 1024 * 1024)
				.enable_all()
				.build()
				.unwrap()
				.block_on(run_api_and_worker_hybrid_e2e(fixture));
		})
		.unwrap()
		.join()
		.unwrap();
}

async fn run_api_and_worker_hybrid_e2e(fixture: common::ApplicationFixture) {
	let (_redis_container, redis_url) = start_redis().await;
	let api_cache = Arc::new(
		JournalCache::with_redis(&redis_url, Some(Duration::from_secs(300)), 1)
			.await
			.expect("API HybridCache connects to Redis"),
	);
	let worker_cache = Arc::new(
		JournalCache::with_redis(&redis_url, Some(Duration::from_secs(300)), 1)
			.await
			.expect("Worker HybridCache connects to Redis"),
	);
	assert!(api_cache.is_hybrid());
	assert!(worker_cache.is_hybrid());

	let base_federation = Federation::inject(&fixture.application.context)
		.await
		.unwrap();
	let mut profile = (*base_federation.store.capabilities.0).clone();
	profile.admission = true;
	let capabilities = aidash_server::capabilities::Runtime::new(profile).unwrap();

	let mut api_federation = base_federation.clone();
	api_federation.store = base_federation
		.store
		.clone()
		.with_journal_cache(api_cache.clone());
	api_federation.store.capabilities = capabilities.clone();
	let api_app = common::application(api_federation.clone()).await;

	let mut worker_federation = base_federation.clone();
	worker_federation.store = base_federation
		.store
		.clone()
		.with_journal_cache(worker_cache.clone());
	worker_federation.store.capabilities = capabilities;
	let worker = Harness {
		federation: worker_federation.clone(),
	};

	let plan = json!({
		"revision": 0,
		"operations": [
			{
				"operation": "append",
				"task": {
					"id": "alpha",
					"deliverable": "Alpha report",
					"completion_criteria": "Alpha done",
					"topology": worker_topology(),
					"dependencies": []
				}
			},
			{
				"operation": "append",
				"task": {
					"id": "beta",
					"deliverable": "Beta report",
					"completion_criteria": "Beta done",
					"topology": worker_topology(),
					"dependencies": []
				}
			}
		]
	});
	let conductor_script = Arc::new(Mutex::new(VecDeque::from(vec![
		call(
			"goal_propose",
			json!({"goal": "Deliver Alpha and Beta reports."}),
		),
		call("task_plan_apply", json!({"document": plan.to_string()})),
	])));
	let script_ref = conductor_script.clone();
	let router = StubRouter::new()
		.route(
			"/v1/chat/completions",
			http::Method::POST,
			common::upstream_fixtures::reply(move |request: reinhardt::Request| {
				let body: Value = request.json().unwrap();
				let is_conductor = body["tools"].as_array().is_some_and(|tools| {
					tools
						.iter()
						.any(|tool| tool["function"]["name"] == "task_plan_apply")
				});
				let msg = if is_conductor {
					script_ref
						.lock()
						.unwrap()
						.pop_front()
						.unwrap_or_else(|| call("task_plan_read", json!({})))
				} else {
					let is_member = body["tools"].as_array().is_some_and(|tools| {
						tools
							.iter()
							.any(|tool| tool["function"]["name"] == "work_return")
					});
					if is_member {
						call("work_return", json!({"content": "Participant finished"}))
					} else {
						say("Completed")
					}
				};
				async move { provider_reply(msg) }
			}),
		)
		.into_server_router();
	let provider: TestServerGuard = common::upstream_fixtures::upstream(Arc::new(router)).await;

	let (mut policy, alice_token) =
		common::bootstrap_subject(&api_federation, &api_app, &provider.url).await;
	policy["subjects"]["bob"] = json!({"kind": "user"});
	let mut bundle = serde_json::from_value(policy).unwrap();
	let node = NodeAddress::derived(api_federation.config.deployment.as_str(), "acme");
	aidash_application::registry::system::install_subjects(&mut bundle, &node);
	common::replace_policy(&api_federation.store, "acme", json!(bundle)).await;
	let (status, setting) = common::request(
		&api_app,
		&alice_token,
		"PUT",
		&format!("/api/nodes/{}/thread-visibility", node.node),
		json!({"node_readable": true}),
	)
	.await;
	assert_eq!(status, 200, "{setting}");

	let (status, opened) = common::post(
		&api_app,
		&alice_token,
		"/api/threads",
		json!({
			"request": "Run Alpha and Beta",
			"node": node.node,
			"task_model": {"model": {"id": "model", "version": "1.0.0"}}
		}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	let thread: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
	let run_id = aidash_server::database::test_root(async |outside| {
		api_federation
			.store
			.runs(outside, &aidash_application::tenancy::TEST_FIXTURE)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.thread_id == thread)
	.unwrap()
	.id;

	// Drive real worker loop so Conductor applies plan (and runs `activity_cached` on `worker_cache`).
	for _ in 0..40 {
		let worked = Box::pin(worker.worker_once()).await.unwrap();
		let run = aidash_server::database::test_root(async |outside| {
			worker_federation
				.store
				.run(outside, &aidash_application::tenancy::TEST_FIXTURE, run_id)
				.await
		})
		.await
		.unwrap();
		if !worked {
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
		if run.phase() == RunPhase::Waiting
			&& conductor_script.lock().unwrap().is_empty()
			&& worker_cache.stats().journal_full_rebuilds >= 2
		{
			break;
		}
		assert!(
			!run.phase().is_terminal(),
			"conductor run ended unexpectedly: {:?}",
			run.causes
		);
	}
	let root_after = aidash_server::database::test_root(async |outside| {
		worker_federation
			.store
			.run(outside, &aidash_application::tenancy::TEST_FIXTURE, run_id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		root_after.phase(),
		RunPhase::Waiting,
		"conductor script did not settle into Waiting: {root_after:?}"
	);
	let w_stats = worker_cache.stats();
	assert!(
		w_stats.journal_full_rebuilds >= 2,
		"worker populated both subnode journals into Redis L2: {w_stats:?}"
	);

	// 1. API HTTP server has cold L1 -> GET /api/threads/{id}/topology hits Redis L2 (zero full rebuilds!).
	assert_eq!(api_cache.stats().journal_full_rebuilds, 0);
	let path = format!("/api/threads/{thread}/topology");
	let (status, card_1) = common::get(&api_app, &alice_token, &path).await;
	assert_eq!(status, 200, "{card_1}");
	let a_stats_1 = api_cache.stats();
	assert_eq!(
		a_stats_1.journal_full_rebuilds, 0,
		"API must reuse Worker's Redis L2 entry without PG full rebuild: {a_stats_1:?}"
	);
	assert!(
		a_stats_1.journal_exact_hits >= 2 || a_stats_1.journal_delta_hits >= 1,
		"expected Redis L2 hit or delta replay on API side: {a_stats_1:?}"
	);
	assert!(
		card_1["task_plan"]["plan"]["entries"]
			.get("alpha")
			.is_some()
	);
	assert!(card_1["task_plan"]["plan"]["entries"].get("beta").is_some());

	// 2. Second HTTP GET hits promoted L1 with zero rebuilds and identical plan/cards.
	let (status, card_2) = common::get(&api_app, &alice_token, &path).await;
	assert_eq!(status, 200, "{card_2}");
	let a_stats_2 = api_cache.stats();
	assert_eq!(a_stats_2.journal_full_rebuilds, 0);
	assert!(
		a_stats_2.journal_exact_hits > a_stats_1.journal_exact_hits,
		"second API read must hit promoted L1: before={a_stats_1:?} after={a_stats_2:?}"
	);
	assert_eq!(
		card_1["task_plan"]["plan"]["entries"],
		card_2["task_plan"]["plan"]["entries"]
	);
	assert_eq!(card_1["task_plan"]["cards"], card_2["task_plan"]["cards"]);

	// 3. Independent authority recheck on API HTTP read when Bob's subnode permission changes!
	let bob_cred = common::issued_credential(&api_federation.store, "acme", "bob").await;
	let bob_token = bob_cred["token"].as_str().unwrap();
	let (status, bob_card_before) = common::get(&api_app, bob_token, &path).await;
	assert_eq!(status, 200, "{bob_card_before}");
	assert!(
		bob_card_before["task_plan"]["plan"]["entries"]
			.get("alpha")
			.is_some()
	);
	assert!(
		bob_card_before["task_plan"]["plan"]["entries"]
			.get("beta")
			.is_some()
	);

	let subnode_alpha = card_1["task_plan"]["cards"]["alpha"].as_str().unwrap();
	let subnode_beta = card_1["task_plan"]["cards"]["beta"].as_str().unwrap();
	let mut revoked_bundle: aidash_domain::policy::PolicyBundle = serde_json::from_value(json!({
		"tenant": "acme",
		"subjects": {
			"alice": {"kind": "user"},
			"bob": {"kind": "user"}
		},
		"policies": [
			{
				"id": "all-read",
				"effect": "allow",
				"subjects": {"any": true},
				"actions": ["*"],
				"resources": {"kinds": ["*"]}
			},
			{
				"id": "deny-bob-alpha",
				"effect": "deny",
				"subjects": {"ids": ["bob"]},
				"actions": ["*"],
				"resources": {"kinds": ["thread", "task", "message"], "ids": [subnode_alpha]}
			}
		]
	}))
	.unwrap();
	aidash_application::registry::system::install_subjects(&mut revoked_bundle, &node);
	common::replace_policy(&api_federation.store, "acme", json!(revoked_bundle)).await;

	let (status, bob_card_after) = common::get(&api_app, bob_token, &path).await;
	assert_eq!(status, 200, "{bob_card_after}");
	assert!(
		bob_card_after["task_plan"]["plan"]["entries"]
			.get("alpha")
			.is_none(),
		"Bob must not see restricted alpha subnode even with hot cache: {bob_card_after}"
	);
	assert!(
		bob_card_after["task_plan"]["cards"]
			.get(subnode_alpha)
			.is_none()
	);
	assert!(bob_card_after["task_plan"]["cards"].get("alpha").is_none());
	assert!(
		bob_card_after["task_plan"]["plan"]["entries"]
			.get("beta")
			.is_some(),
		"Bob still sees beta: {bob_card_after}"
	);
	assert_eq!(
		bob_card_after["task_plan"]["cards"]["beta"],
		json!(subnode_beta)
	);
	assert_eq!(api_cache.stats().journal_full_rebuilds, 0);

	let (runtime, url, schema) = fixture.runtime.parts();
	common::cleanup(runtime, &url, &schema).await;
}
