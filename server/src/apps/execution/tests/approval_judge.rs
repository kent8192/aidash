//! Route selection and settlement by the built-in Auto approval judge.
#![allow(clippy::disallowed_methods)] // Fixture reads across Tenant boundaries.
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
#[allow(unused_imports)]
use aidash_server_test_support::tenant_openrouter;

use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::{domain::RunPhase, harness::Harness};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use serde_json::{Value, json};

#[rstest::rstest]
#[case::fallback_allows(503, 0.05, "Cloudflare", true, None)]
#[case::fallback_blocks(503, 0.9, "Cloudflare", true, Some("destructive"))]
#[case::account_refusal(402, 0.05, "Cloudflare", false, Some("unavailable"))]
#[case::fallback_reports_an_unlisted_host(503, 0.0, "Unlisted host", true, Some("unavailable"))]
#[tokio::test]
async fn the_auto_judge_settles_the_tool_call_using_eligible_routes(
	#[case] status: u16,
	#[case] risk: f64,
	#[case] reported_host: &'static str,
	#[case] fallback_expected: bool,
	#[case] block_reason: Option<&str>,
	#[future(awt)]
	#[from(common::runtime)]
	runtime: common::RuntimeFixture,
) {
	let (mut f, url, schema) = runtime.parts();
	let openrouter = tenant_openrouter::install(&mut f);
	let upstream = MockServiceWorker::new();
	upstream.handle(rest::post("/v1/chat/completions").respond_with(|request| {
		let body: Value = request.body_json().unwrap();
		let called = body["messages"]
			.as_array()
			.unwrap()
			.iter()
			.any(|message| message["role"] == "tool");
		let message = if called {
			json!({"role":"assistant","content":"Saved"})
		} else {
			json!({"role":"assistant","content":null,"tool_calls":[{"id":"call-save","type":"function",
				"function":{"name":"plugin_0","arguments":"{\"note\":\"save the report\"}"}}]})
		};
		let finish = if called { "stop" } else { "tool_calls" };
		MockResponse::json(
			json!({"choices":[{"index":0,"finish_reason":finish,"message":message}],
			"usage":{"prompt_tokens":1,"completion_tokens":1}}),
		)
	}));
	upstream.handle(rest::post("/effect").respond(MockResponse::json(json!({"saved":true}))));

	upstream.handle(
		rest::post("/api/v1/systemone")
			.respond(MockResponse::text("private route failure").with_status(status)),
	);
	upstream.handle(
		rest::post("/api/alpha/decisions").respond_with(move |request| {
			let input: Value = request.body_json().unwrap();
			let answers: serde_json::Map<_, _> = input["questions"]
				.as_object()
				.unwrap()
				.keys()
				.map(|name| {
					(
						name.clone(),
						json!({"noul": if name == "destructive" {risk} else {0.0}}),
					)
				})
				.collect();
			MockResponse::json(
				json!({"model":"cloudflare/clef","provider":reported_host,"answers":answers}),
			)
		}),
	);
	upstream.start().await;

	let app = common::application(f.clone()).await;
	let (mut policy, token, task) =
		common::bootstrap_requiring_tool_call_approval(&f, &app, &upstream.url()).await;
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"alice-auto","effect":"allow","subjects":{"ids":["alice"]},
		"actions":["approval.mode.auto"],"resources":{"kinds":["approval_mode"]}
	}));
	common::replace_policy(&f.store, "acme", policy).await;
	openrouter.connect("acme").await;
	*openrouter.endpoint.lock().unwrap() = format!("{}/api/v1", upstream.url());
	let alice = common::BrowserMapping::new(&f, "acme", "alice").await;
	let (code, prefs) = alice
		.send(
			"PUT",
			"/api/tenants/acme/approval-preferences/mine",
			json!({"expected_revision":0,"default_mode":"auto"}),
		)
		.await;
	assert_eq!(code, 200, "{prefs}");
	assert_eq!(prefs["default_mode"], "auto");
	let (code, claimed) = common::post(
		&app,
		&token,
		&format!("/api/tasks/{task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(code, 200, "{claimed}");

	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == task)
	.unwrap();
	let harness = Harness {
		federation: f.clone(),
	};
	for _ in 0..24 {
		let current = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
		if current.phase() == RunPhase::Completed {
			break;
		}
		assert!(
			common::awaited_tool_call(&current).is_none(),
			"Auto waited for a person"
		);
		harness.worker_once().await.unwrap();
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase(),
		RunPhase::Completed
	);

	assert_eq!(upstream.calls_to("/api/v1/systemone").count(), 1);
	let fallback = upstream.calls_to("/api/alpha/decisions").all();
	assert_eq!(fallback.len(), usize::from(fallback_expected));
	if let Some(call) = fallback.first() {
		let body: Value = call.body_json().unwrap();
		assert_eq!(body["model"], "cloudflare/clef");
		assert_eq!(
			body["provider"]["only"],
			json!(["cloudflare", "deepinfra", "primeintellect"])
		);
	}
	let (code, cards) = common::get(&app, &token, "/api/capabilities/approvals").await;
	assert_eq!(code, 200, "{cards}");
	let items = cards["items"].as_array().unwrap();
	assert_eq!(items.len(), 1, "{cards}");
	let card = &items[0];
	if let Some(reason) = block_reason {
		assert_eq!(card["state"], "denied", "{card}");
		assert_eq!(card["refused_by"], json!({"mode":"auto","reason":reason}));
		assert_eq!(upstream.calls_to("/effect").count(), 0);
	} else {
		assert_eq!(card["state"], "consumed", "{card}");
		assert_eq!(card["given_by"]["mode"], "auto");
		assert!(card["given_by"]["decision"].is_string());
		assert_eq!(upstream.calls_to("/effect").count(), 1);
	}
	assert!(!cards.to_string().contains("private route failure"));
	assert!(!cards.to_string().contains("Unlisted host"));
	upstream.stop().await;
	common::cleanup(f, &url, &schema).await;
}
