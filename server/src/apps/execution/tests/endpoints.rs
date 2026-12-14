use crate::endpoint::{EndpointFixture, assert_json, endpoint};
use aidash_application::tenancy::TenancyScope;
use rstest::rstest;
use serde_json::{Value, json};

async fn event_thread(app: &EndpointFixture, title: &str) -> String {
	let scope = TenancyScope::tenant("acme").unwrap();
	app.runtime
		.store
		.create_thread(&scope, "alice", title)
		.await
		.unwrap()
		.id
		.to_string()
}

#[rstest]
#[tokio::test]
async fn public_health_and_openapi_use_the_registered_routes(#[future] endpoint: EndpointFixture) {
	// Arrange
	let app = endpoint.await;
	// Act
	let health = app.anonymous.get("/health").await.unwrap();
	let schema = app.anonymous.get("/api/openapi.json").await.unwrap();
	// Assert
	assert_eq!(assert_json(health, 200)["status"], "ok");
	let schema = assert_json(schema, 200);
	assert!(schema["paths"]["/api/threads"].is_object());
}

#[rstest]
#[tokio::test]
async fn model_picker_coalesces_refresh_and_recovers_from_a_catalog_outage(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_integrations::openrouter::OpenRouterCatalog;
	use aidash_server::apps::execution::services::management::CatalogForTest;
	use reinhardt::di::{KeyedFactoryOutput, SelfKey};
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
	use std::sync::{
		Arc,
		atomic::{AtomicI64, Ordering::Relaxed},
	};

	let app = endpoint.await;
	let (member, _) = crate::endpoint::tenant_member(&app).await;
	let upstream = MockServiceWorker::new();
	let seconds = Arc::new(AtomicI64::new(0));
	let upstream_time = seconds.clone();
	upstream.handle(
		rest::get("/api/v1/models")
			.expect(4)
			.respond_with(move |_| {
				let elapsed = upstream_time.load(Relaxed);
				if matches!(elapsed, 600 | 86_400) {
					return MockResponse::json(json!({"error":"catalog offline"})).with_status(503);
				}
				let model = |id, supported| {
					json!({
						"id":id,"name":id,"context_length":8192,"top_provider":{"max_completion_tokens":4096},
						"pricing":{"prompt":"1","completion":"1"},
						"architecture":{"input_modalities":["text"],"output_modalities":["text"]},
						"supported_parameters":supported
					})
				};
				let id = if elapsed == 0 {
					"vendor/original"
				} else {
					"vendor/replacement"
				};
				MockResponse::json(
					json!({"data":[model(id, vec!["tools"]), model("vendor/no-tools", vec![])]}),
				)
			}),
	);
	let upstream_time = seconds.clone();
	upstream.handle(
		rest::get("/api/v1/endpoints/zdr")
			.expect(2)
			.respond_with(move |_| {
				if upstream_time.load(Relaxed) == 0 {
					MockResponse::json(
						json!({"data":[{"model_id":"vendor/original","tag":"provider","safety_retention":false}]}),
					)
				} else {
					MockResponse::json(json!({"error":"retention catalog offline"}))
						.with_status(503)
				}
			}),
	);
	upstream.start().await;
	let source = OpenRouterCatalog::new(app.runtime.client.clone())
		.with_base_url_for_test(format!("{}/api/v1", upstream.url()));
	let clock = seconds.clone();
	app.context.set_singleton(
		KeyedFactoryOutput::<SelfKey<CatalogForTest>, CatalogForTest>::new(
			CatalogForTest::new_for_test(Arc::new(source), move || {
				chrono::DateTime::from_timestamp(1_800_000_000 + clock.load(Relaxed), 0).unwrap()
			}),
		),
	);

	let path = "/api/providers/openrouter/models";
	let (first, concurrent) = tokio::join!(member.get(path), member.get(path));
	let first = assert_json(first.unwrap(), 200);
	assert_eq!(assert_json(concurrent.unwrap(), 200), first);
	assert_eq!(first["stale"], false);
	assert_eq!(first["models"].as_array().unwrap().len(), 1);
	assert_eq!(first["models"][0]["id"], "vendor/original");
	assert_eq!(first["models"][0]["zero_data_retention"], "strict");
	assert_eq!(upstream.all_calls().len(), 2);

	for elapsed in [600, 620] {
		seconds.store(elapsed, Relaxed);
		let stale = assert_json(member.get(path).await.unwrap(), 200);
		assert_eq!(stale["stale"], true);
		assert_eq!(stale["fetched_at"], first["fetched_at"]);
		assert_eq!(stale["models"], first["models"]);
		assert_eq!(upstream.all_calls().len(), 3, "retry floor at {elapsed}s");
	}
	seconds.store(86_400, Relaxed);
	let expired = assert_json(member.get(path).await.unwrap(), 500);
	assert!(
		expired.get("models").is_none(),
		"an expired catalog must not be served"
	);
	seconds.store(86_430, Relaxed);
	let recovered = assert_json(member.get(path).await.unwrap(), 200);
	assert_eq!(recovered["stale"], false);
	assert_eq!(recovered["models"][0]["id"], "vendor/replacement");
	assert_ne!(recovered["fetched_at"], first["fetched_at"]);
	assert_eq!(recovered["zero_data_retention"], json!({}));
	assert!(recovered["models"][0].get("zero_data_retention").is_none());
	upstream.verify();
}

#[rstest]
#[tokio::test]
async fn event_queries_honor_thread_and_cursor_parameters(#[future] endpoint: EndpointFixture) {
	// Arrange
	let app = endpoint.await;
	let (member, _) = crate::endpoint::tenant_member(&app).await;
	let id = event_thread(&app, "Selected").await;
	event_thread(&app, "Excluded").await;
	assert_json(
		member
			.patch(
				&format!("/api/threads/{id}"),
				&json!({"revision":0,"title":"Step"}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	// Act
	let first = assert_json(
		member
			.get(&format!("/api/events?thread_id={id}&after=0"))
			.await
			.unwrap(),
		200,
	)["events"]
		.clone();
	let cursor = first[0]["sequence"].as_i64().unwrap();
	let next = member
		.get(&format!("/api/events?thread_id={id}&after={cursor}"))
		.await
		.unwrap();
	// Assert
	assert_eq!(first.as_array().unwrap().len(), 2);
	assert!(
		first
			.as_array()
			.unwrap()
			.iter()
			.all(|event| event["thread_id"] == id)
	);
	let next = assert_json(next, 200)["events"].clone();
	assert_eq!(next.as_array().unwrap().len(), 1);
	assert_eq!(next[0]["kind"], "thread.updated");
	assert!(next[0]["sequence"].as_i64().unwrap() > cursor);
}

#[rstest]
#[tokio::test]
async fn event_stream_flushes_live_changes_and_resumes_from_last_event_id(
	#[future] endpoint: EndpointFixture,
	#[from(reinhardt::test::fixtures::http_client)] http_client: reqwest::Client,
) {
	// Arrange
	let app = endpoint.await;
	// The endpoint fixture has no broker listener. Reconcile sooner than the
	// frame deadline so this exercises fallback delivery deterministically.
	app.context
		.set_singleton(reinhardt::di::KeyedFactoryOutput::<
			reinhardt::di::SelfKey<aidash_server::sse::Service>,
			aidash_server::sse::Service,
		>::new(aidash_server::sse::Service::new(
			aidash_server::sse::Settings {
				reconcile_interval: std::time::Duration::from_millis(250),
				..Default::default()
			},
		)));
	let (member, token) = crate::endpoint::tenant_member(&app).await;
	let id = event_thread(&app, "Stream selection").await;
	event_thread(&app, "Excluded from stream").await;
	let client = http_client.clone();
	let url = format!("{}/api/events/stream?thread_id={id}", app.server.url);
	// Act
	let mut response = client.get(&url).bearer_auth(&token).send().await.unwrap();
	// Assert
	assert_eq!(response.status(), 200);
	assert_eq!(response.headers()["content-type"], "text/event-stream");
	assert!(!response.headers().contains_key("content-length"));
	let first = next_frame(&mut response).await;
	assert!(first.contains("thread.created"), "{first}");
	assert!(first.contains(&id), "{first}");
	assert!(!first.contains("Excluded from stream"));
	let cursor = first
		.lines()
		.find_map(|line| line.strip_prefix("id: "))
		.unwrap();
	assert_json(
		member
			.patch(
				&format!("/api/threads/{id}"),
				&json!({
					"revision":0, "title":"Live"
				}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let next = next_frame(&mut response).await;
	assert!(next.contains("thread.updated"), "{next}");
	drop(response);
	let mut resumed = client
		.get(&url)
		.bearer_auth(&token)
		.header("Last-Event-ID", cursor)
		.send()
		.await
		.unwrap();
	let resumed_frame = next_frame(&mut resumed).await;
	assert!(resumed_frame.contains("thread.updated"), "{resumed_frame}");
	assert!(!resumed_frame.contains("thread.created"));
}

#[rstest]
#[tokio::test]
async fn deployment_administrators_and_other_tenants_read_no_events_or_event_streams(
	#[future] endpoint: EndpointFixture,
	#[from(reinhardt::test::fixtures::http_client)] http_client: reqwest::Client,
) {
	// Arrange: a Tenant Subject has a Thread with events.
	let app = endpoint.await;
	let (member, _) = crate::endpoint::tenant_member(&app).await;
	let id = event_thread(&app, "Private to the Tenant").await;
	let other = crate::endpoint::tenant_token(&app.runtime.store, "globex").await;
	let administrator = &crate::endpoint::administrator_token(&app.runtime.store.pool).await;
	let stream = format!("{}/api/events/stream?thread_id={id}", app.server.url);

	// Act and Assert: the shared bearer is refused on event reads.
	for path in [
		"/api/events".to_owned(),
		format!("/api/events?thread_id={id}&after=0"),
	] {
		let response = app.deployment_administrator.get(&path).await.unwrap();
		assert_eq!(response.status_code(), 403, "{path}");
		assert!(!response.text().contains(&id), "{path}");
	}
	// It is refused on the event stream, fresh and when resuming from a cursor.
	for cursor in [None, Some("0"), Some("1")] {
		let mut request = http_client.get(&stream).bearer_auth(administrator);
		if let Some(cursor) = cursor {
			request = request.header("Last-Event-ID", cursor);
		}
		let response = request.send().await.unwrap();
		assert_eq!(response.status(), 403, "{cursor:?}");
		assert!(!response.text().await.unwrap().contains(&id), "{cursor:?}");
	}
	// Without a Thread filter the stream is still Tenant content: refused.
	let unfiltered = http_client
		.get(format!("{}/api/events/stream", app.server.url))
		.bearer_auth(administrator)
		.send()
		.await
		.unwrap();
	assert_eq!(unfiltered.status(), 403, "unfiltered event stream");
	assert!(!unfiltered.text().await.unwrap().contains(&id));
	// Another Tenant's Subject sees none of this Tenant's events.
	let response = http_client
		.get(format!(
			"{}/api/events?thread_id={id}&after=0",
			app.server.url
		))
		.bearer_auth(&other)
		.send()
		.await
		.unwrap();
	let status = response.status();
	let body = response.text().await.unwrap();
	if status.is_success() {
		let page: Value = serde_json::from_str(&body).unwrap();
		assert_eq!(
			page,
			json!({"cursor": 0, "partial": false, "events": [], "unconfirmed": []})
		);
	}
	assert!(!body.contains(&id), "{body}");
	// The authorized Tenant Subject still reads them.
	let events = assert_json(
		member
			.get(&format!("/api/events?thread_id={id}&after=0"))
			.await
			.unwrap(),
		200,
	);
	assert_eq!(events["events"].as_array().unwrap().len(), 1);
}

async fn next_frame(response: &mut reqwest::Response) -> String {
	tokio::time::timeout(std::time::Duration::from_secs(5), async {
		let mut bytes = Vec::new();
		loop {
			let chunk = response.chunk().await.unwrap().expect("SSE remains open");
			bytes.extend_from_slice(&chunk);
			if bytes.ends_with(b"\n\n") {
				return String::from_utf8(bytes).unwrap();
			}
			assert!(bytes.len() < 65536, "bounded SSE fixture frame");
		}
	})
	.await
	.expect("an SSE frame must arrive without completing the stream")
}
