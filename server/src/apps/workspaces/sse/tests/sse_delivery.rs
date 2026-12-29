#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
#[path = "sse_delivery/common_auth.rs"]
mod common_auth;
#[path = "sse_delivery/edge_cases.rs"]
mod edge_cases;
#[allow(unused_imports)]
use aidash_server_test_support::otlp;
#[path = "sse_delivery/process.rs"]
mod process;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{domain::Event, federation::Federation, sse};
use common::*;
use futures_util::FutureExt;
use futures_util::{StreamExt, stream::BoxStream};
use http::Request;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder as _};
use rstest::fixture;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

use uuid::Uuid;

type Frames = BoxStream<'static, Result<bytes::Bytes, Box<dyn std::error::Error + Send + Sync>>>;

#[derive(Clone)]
struct Fixture {
	_owner: common::ApplicationFixture,
	streaming_client: reqwest::Client,
	f: Federation,
	url: String,
	schema: String,
	app: common::TestApplication,
	service: sse::Service,
	token: String,
	credential: Uuid,
	threads: Vec<Uuid>,
}
impl Fixture {
	async fn open(
		&self,
		after: i64,
		thread: Option<Uuid>,
		header: Option<&str>,
	) -> reinhardt::Response {
		let mut path = format!("/api/events/stream?after={after}");
		if let Some(id) = thread {
			path.push_str(&format!("&thread_id={id}"));
		}
		let mut request =
			Request::get(path).header("authorization", format!("Bearer {}", self.token));
		if let Some(header) = header {
			request = request.header("last-event-id", header);
		}
		self.app
			.clone()
			.native_oneshot(request.body(bytes::Bytes::new()).unwrap())
			.await
			.unwrap()
	}
	async fn stream(&self, after: i64, thread: Option<Uuid>, header: Option<&str>) -> Frames {
		let mut response = self.open(after, thread, header).await;
		assert_eq!(response.status, 200);
		response.take_stream_body().unwrap().boxed()
	}
	async fn subscriber(
		&self,
	) -> (
		tokio::sync::watch::Sender<bool>,
		tokio::task::JoinHandle<()>,
	) {
		let (stop, stopping) = tokio::sync::watch::channel(false);
		let service = self.service.clone();
		let url = self.f.config.nats_url.clone();
		let node = self.f.config.deployment.to_string();
		let task = tokio::spawn(async move {
			service.run(&url, &node, stopping).await.unwrap();
		});
		until(|| self.service.snapshot().transport_ready).await;
		(stop, task)
	}
	async fn emit(&self, thread: Uuid, number: usize) -> Event {
		test_root(async |outside| {
			self.f
				.store
				.emit(
					outside,
					&TEST_FIXTURE,
					Some(thread),
					"thread.updated",
					json!({"id":thread,"number":number}),
				)
				.await
		})
		.await
		.unwrap()
	}
	async fn finish(&self) {
		self.service.shutdown();
		until(|| self.service.snapshot().registered_scopes == 0).await;
		cleanup(self.f.clone(), &self.url, &self.schema).await;
	}
}
async fn until(mut predicate: impl FnMut() -> bool) {
	tokio::time::timeout(Duration::from_secs(10), async {
		while !predicate() {
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("condition deadline");
}
async fn frame(stream: &mut Frames) -> (i64, Value) {
	let bytes = tokio::time::timeout(Duration::from_secs(3), stream.next())
		.await
		.expect("notification delivery deadline")
		.expect("stream ended")
		.unwrap();
	let text = String::from_utf8(bytes.to_vec()).unwrap();
	assert!(text.contains("event: mesh"), "{text}");
	let id = text
		.lines()
		.find_map(|line| line.strip_prefix("id: "))
		.unwrap()
		.parse()
		.unwrap();
	let data = text
		.lines()
		.find_map(|line| line.strip_prefix("data: "))
		.unwrap();
	(id, serde_json::from_str(data).unwrap())
}
async fn hint(client: &async_nats::Client, f: &Federation, payload: Value) {
	client
		.publish(
			format!(
				"aidash.{}.events",
				f.config
					.deployment
					.as_str()
					.strip_prefix("aidash://")
					.unwrap()
			),
			payload.to_string().into(),
		)
		.await
		.unwrap();
	client.flush().await.unwrap();
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hints_are_scoped_untrusted_and_loss_recovers_from_postgres(
	#[from(sse_fixture)]
	#[with(Duration::from_secs(1), Duration::from_secs(30), 128)]
	root: SseFuture,

	#[future(awt)]
	#[from(sse_subscription)]
	#[with(root.clone())]
	subscription: SseSubscription,
) {
	let fixture = root.await;
	let (stop, subscriber) = subscription;
	let ws = fixture.threads[0];
	let other = fixture.threads[1];
	let mut selected = fixture.stream(-1, Some(ws), None).await;
	let mut all = fixture.stream(-1, None, None).await;
	let mut unrelated = fixture.stream(-1, Some(other), None).await;
	until(|| fixture.service.snapshot().query_causes[0] >= 6).await;
	let nats = aidash_integrations::nats::connection::connect(&fixture.f.config.nats_url)
		.await
		.unwrap();
	// Unknown UUIDs, incorrect Thread hints and supplied data never become frames.
	hint(&nats, &fixture.f, json!({"specversion":"1.0","id":Uuid::new_v4(),"source":fixture.f.config.deployment,"subject":ws,"sequence":i64::MAX,"data":{"secret":"forged"},"dataref":"http://127.0.0.1:1/must-not-fetch"})).await;
	// Use a real Thread source and envelope. Only the untrusted hint claims
	// a sequence. The writer receipt itself is just the pending event ID.
	let mut pending_hint = test_root(async |outside| {
		fixture
			.f
			.store
			.events(outside, &TEST_FIXTURE, 0, Some(ws), 1)
			.await
	})
	.await
	.unwrap()[0]
		.cloud_event(fixture.f.config.deployment.as_str());
	let mut tx = fixture.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let rolled_back = fixture
		.f
		.store
		.event(
			&mut tx,
			Some(ws),
			"thread.updated",
			json!({"secret":"uncommitted"}),
		)
		.await
		.unwrap();
	pending_hint["id"] = json!(rolled_back);
	pending_hint["type"] = json!("thread.updated");
	pending_hint["sequence"] = json!(i64::MAX);
	pending_hint["data"] = json!({"secret":"uncommitted"});
	hint(&nats, &fixture.f, pending_hint).await;
	assert!(
		tokio::time::timeout(Duration::from_millis(150), selected.next())
			.await
			.is_err()
	);
	tx.rollback().await.unwrap();
	hint(
		&nats,
		&fixture.f,
		json!({"id":Uuid::new_v4(),"specversion":"1.0","source":"aidash://wrong","subject":ws}),
	)
	.await;
	hint(&nats, &fixture.f, json!("malformed")).await;
	let first = fixture.emit(ws, 1).await;
	let second = fixture.emit(ws, 2).await;
	// Duplicate and reverse order are merely wakeups; only canonical order is emitted.
	hint(
		&nats,
		&fixture.f,
		second.cloud_event(fixture.f.config.deployment.as_str()),
	)
	.await;
	hint(
		&nats,
		&fixture.f,
		first.cloud_event(fixture.f.config.deployment.as_str()),
	)
	.await;
	hint(
		&nats,
		&fixture.f,
		second.cloud_event(fixture.f.config.deployment.as_str()),
	)
	.await;
	for stream in [&mut selected, &mut all] {
		for event in [&first, &second] {
			assert_eq!(
				frame(stream).await,
				(
					event.sequence,
					event.cloud_event(fixture.f.config.deployment.as_str())
				)
			);
		}
	}
	assert!(
		tokio::time::timeout(Duration::from_millis(100), unrelated.next())
			.await
			.is_err()
	);
	assert_eq!(fixture.service.snapshot().rejected_notifications, 2);
	// No hint for the final committed event. Independent fallback must recover it.
	let missed = fixture.emit(ws, 3).await;
	let began = Instant::now();
	assert_eq!(frame(&mut selected).await.0, missed.sequence);
	assert!(began.elapsed() < Duration::from_millis(1500));
	assert!(fixture.service.snapshot().query_causes[3] > 0);
	stop.send_replace(true);
	subscriber.await.unwrap();
	drop((selected, all, unrelated));
	fixture.finish().await;
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bounded_pages_drain_denied_history_and_preserve_cursor_contract(
	#[future(awt)]
	#[from(sse_fixture)]
	#[with(Duration::from_secs(60), Duration::from_secs(30), 128)]
	root: Arc<Fixture>,
) {
	let fixture = root;
	let ws = fixture.threads[0];
	let mut tx = fixture.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let mut expected_ids = Vec::new();
	for n in 0..550 {
		let kind = if n < 325 {
			"unrecognized.private-event"
		} else {
			"thread.updated"
		};
		let event = fixture
			.f
			.store
			.event(&mut tx, Some(ws), kind, json!({"id":ws,"number":n}))
			.await
			.unwrap();
		if n >= 325 {
			expected_ids.push(event);
		}
	}
	tx.commit().await.unwrap();
	let history = test_root(async |outside| {
		fixture
			.f
			.store
			.events(outside, &TEST_FIXTURE, 0, Some(ws), 1000)
			.await
	})
	.await
	.unwrap();
	let created = history[0].sequence;
	let expected: Vec<_> = history
		.into_iter()
		.filter(|event| expected_ids.contains(&event.id))
		.collect();
	assert_eq!(
		expected.iter().map(|event| event.id).collect::<Vec<_>>(),
		expected_ids
	);
	let began = Instant::now();
	let mut stream = fixture
		.stream(0, Some(ws), Some(&created.to_string()))
		.await;
	for event in &expected {
		assert_eq!(
			frame(&mut stream).await,
			(
				event.sequence,
				event.cloud_event(fixture.f.config.deployment.as_str())
			)
		);
	}
	assert!(
		began.elapsed() < Duration::from_secs(10),
		"backlog must not wait for the 60s fallback"
	);
	assert_eq!(fixture.service.snapshot().query_causes[3], 0);
	assert!(fixture.service.snapshot().query_causes[4] >= 5);
	let mut malformed = fixture
		.stream(created, Some(ws), Some("not-a-number"))
		.await;
	assert_eq!(frame(&mut malformed).await.0, expected[0].sequence);
	let mut future = fixture.stream(i64::MAX, Some(ws), None).await;
	let mut tail = fixture.stream(-1, Some(ws), None).await;
	assert!(
		tokio::time::timeout(Duration::from_millis(100), future.next())
			.await
			.is_err()
	);
	assert!(
		tokio::time::timeout(Duration::from_millis(100), tail.next())
			.await
			.is_err()
	);
	drop((stream, malformed, future, tail));
	fixture.finish().await;
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unpolled_output_expires_but_idle_streams_and_authority_checks_remain_live(
	#[from(sse_fixture)]
	#[with(Duration::from_secs(60), Duration::from_secs(1), 2)]
	root: SseFuture,

	#[future(awt)]
	#[from(sse_subscription)]
	#[with(root.clone())]
	subscription: SseSubscription,
) {
	let fixture = root.await;
	let (stop, subscriber) = subscription;
	let ws = fixture.threads[0];
	let response = fixture.open(0, Some(ws), None).await;
	assert_eq!(response.status, 200); // Intentionally never poll the body.
	let mut idle = fixture.stream(-1, Some(fixture.threads[1]), None).await;
	assert_eq!(fixture.open(-1, None, None).await.status, 503);
	let healthy = fixture.emit(fixture.threads[1], 42).await;
	let nats = aidash_integrations::nats::connection::connect(&fixture.f.config.nats_url)
		.await
		.unwrap();
	hint(
		&nats,
		&fixture.f,
		healthy.cloud_event(fixture.f.config.deployment.as_str()),
	)
	.await;
	assert_eq!(
		frame(&mut idle).await.0,
		healthy.sequence,
		"an unread body must not block other readers"
	);
	until(|| {
		let snapshot = fixture.service.snapshot();
		snapshot.backpressure_disconnects == 1 && snapshot.registered_scopes == 1
	})
	.await;
	assert_eq!(fixture.service.snapshot().registered_scopes, 1);
	assert_eq!(
		fixture.open(-1, None, None).await.status,
		503,
		"the retained response body still owns its admission lease"
	);
	drop(response);
	let replacement = fixture.open(-1, None, None).await;
	assert_eq!(
		replacement.status, 200,
		"dropping the body releases admission"
	);
	until(|| fixture.service.snapshot().query_causes[0] == 5).await;
	let before = fixture.service.snapshot();
	test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: fixture.f.store.control_pool.clone(),
		}
		.revoke_credential(outside, "acme", fixture.credential)
		.await
	})
	.await
	.unwrap();
	until(|| fixture.service.snapshot().registered_scopes == 0).await;
	let after = fixture.service.snapshot();
	assert!(after.authority_checks > before.authority_checks);
	assert_eq!(
		after.event_queries, before.event_queries,
		"revocation does not need an event query"
	);
	drop((idle, replacement));
	stop.send_replace(true);
	subscriber.await.unwrap();
	fixture.finish().await;
}

#[rstest::rstest]
#[case::resume(false)]
#[case::cancel_unpolled_body(true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closed_gate_suppresses_reads_and_resumes_without_a_new_hint(
	#[case] cancel: bool,
	#[future(awt)]
	#[from(sse_fixture)]
	#[with(Duration::from_secs(60), Duration::from_secs(1), 128)]
	root: Arc<Fixture>,
) {
	let fixture = root;
	let ws = fixture.threads[0];
	fixture.emit(ws, 1).await;
	let mut stream = fixture.stream(0, Some(ws), None).await;
	frame(&mut stream).await;
	let mut gate = fixture
		.f
		.store
		.control_pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap();
	// Hold the participant's exclusive visibility lock (ADR 0153).
	aidash_server::database::lock_order::advisory_xact(
		gate.as_mut(),
		aidash_server::database::lock_order::LockResource::AdvisoryVisibility,
		aidash_server::database::lock_order::LockKey::Int(71_153_001),
		vec![Expr::value(71_153_001_i64).into()],
	)
	.await
	.unwrap();
	let before = fixture.service.snapshot();
	assert!(
		tokio::time::timeout(Duration::from_millis(1300), stream.next())
			.await
			.is_err()
	);
	if cancel {
		assert_eq!(fixture.service.snapshot().visibility_waiters, 1);
		fixture.service.shutdown();
		until(|| fixture.service.snapshot().registered_scopes == 0).await;
		assert_eq!(
			fixture.service.snapshot().visibility_waiters,
			0,
			"shutdown clears a body gate wait without another body poll"
		);
		assert_eq!(fixture.service.snapshot().backpressure_disconnects, 0);
		drop(stream);
		gate.rollback().await.unwrap();
		fixture.finish().await;
		return;
	}
	let keepalive = tokio::time::timeout(Duration::from_secs(16), stream.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert!(
		keepalive.starts_with(b":"),
		"visibility wait preserves idle keepalives"
	);
	let after = fixture.service.snapshot();
	assert_eq!(after.event_queries, before.event_queries);
	assert_eq!(after.visibility_waiters, 1);
	assert!(after.gate_checks >= before.gate_checks + 3);
	assert!(after.authority_checks >= before.authority_checks + 3);
	assert_eq!(
		after.backpressure_disconnects, 0,
		"server gate wait is not client backpressure"
	);
	gate.rollback().await.unwrap();
	assert_eq!(frame(&mut stream).await.1["data"]["number"], 1);
	assert_eq!(fixture.service.snapshot().visibility_waiters, 0);
	drop(stream);
	fixture.finish().await;
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn global_stream_filters_revoked_threads_without_rewinding_on_restore(
	#[future(awt)]
	#[from(sse_fixture)]
	#[with(Duration::from_millis(250), Duration::from_secs(30), 128)]
	root: Arc<Fixture>,
) {
	let fixture = root;
	let ws = fixture.threads[0];
	let mut all = fixture.stream(-1, None, None).await;
	let mut selected = fixture.stream(-1, Some(ws), None).await;
	let mut denied = policy(fixture.f.config.deployment.as_str());
	denied["policies"].as_array_mut().unwrap().push(json!({"id":"revoked","effect":"deny","subjects":{"any":true},"actions":["thread.events"],"resources":{"kinds":["thread"],"ids":[ws]}}));
	for (revision, bundle) in [
		(1, denied),
		(
			2,
			json!({"tenant":"acme","subjects":{"alice":{"kind":"user"}},"policies":[]}),
		),
		(3, policy(fixture.f.config.deployment.as_str())),
	] {
		common::replace_policy(&fixture.f.store, "acme", bundle).await;
		match revision {
			1 => {
				fixture.emit(ws, 11).await;
				let allowed = fixture.emit(fixture.threads[1], 12).await;
				assert_eq!(frame(&mut all).await.0, allowed.sequence);
				let terminal = tokio::time::timeout(Duration::from_secs(2), selected.next())
					.await
					.unwrap()
					.unwrap()
					.unwrap();
				assert!(String::from_utf8_lossy(&terminal).contains("event: error"));
				assert!(selected.next().await.is_none());
			}
			2 => {
				assert!(
					tokio::time::timeout(Duration::from_millis(750), all.next())
						.await
						.is_err()
				);
				assert_eq!(
					fixture.service.snapshot().registered_scopes,
					1,
					"valid identity with no Threads stays connected"
				);
			}
			3 => {
				let future = fixture.emit(ws, 13).await;
				assert_eq!(
					frame(&mut all).await.0,
					future.sequence,
					"restoration must not rewind past already scanned history"
				);
			}
			_ => unreachable!(),
		}
	}
	// Existing oversized canonical records remain deliverable, without buffering
	// unbounded numbers of them in the subscriber or serializing a whole page.
	let large = test_root(async |outside| {
		fixture
			.f
			.store
			.emit(
				outside,
				&TEST_FIXTURE,
				Some(ws),
				"thread.updated",
				json!({"id":ws,"text":"x".repeat(300_000)}),
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		frame(&mut all).await,
		(
			large.sequence,
			large.cloud_event(fixture.f.config.deployment.as_str())
		)
	);
	drop((all, selected));
	fixture.finish().await;
}

type SseFuture =
	futures_util::future::Shared<futures_util::future::BoxFuture<'static, Arc<Fixture>>>;
#[fixture]
fn sse_runtime(#[from(common::runtime)] runtime: common::RuntimeFuture) -> common::RuntimeFuture {
	async move {
		let mut r = runtime.await;
		r.federation.config.deployment = aidash_domain::nodes::DeploymentId::parse(&format!(
			"aidash://sse-{}",
			Uuid::new_v4().simple()
		))
		.unwrap();
		r.federation.store.deployment = r.federation.config.deployment.clone();
		r.federation.registry = aidash_server::registry::Registry::new(
			r.federation.store.pool.clone(),
			&r.federation.config.deployment,
		)
		.unwrap();
		r
	}
	.boxed()
	.shared()
}
#[fixture]
fn sse_service(
	#[default(Duration::from_secs(60))] interval: Duration,
	#[default(Duration::from_secs(30))] timeout: Duration,
) -> sse::Service {
	sse::Service::new(sse::Settings {
		reconcile_interval: interval,
		backpressure_timeout: timeout,
	})
}
#[fixture]
fn sse_fixture(
	#[default(Duration::from_secs(60))] interval: Duration,
	#[default(Duration::from_secs(30))] timeout: Duration,
	#[default(128)] slots: usize,
	#[from(sse_service)]
	#[with(interval, timeout)]
	service: sse::Service,
	sse_runtime: common::RuntimeFuture,
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings{sse_connections:slots,..Default::default()},service.clone(),Arc::new(|r|r),sse_runtime.clone())]
	application: common::ApplicationFuture,
	#[from(common::streaming_http_client)] streaming_client: reqwest::Client,
) -> SseFuture {
	let _ = (interval, timeout, slots, sse_runtime);
	async move {
		let application_fixture = application.await;
		let (f, url, schema) = application_fixture.runtime.parts();
		let app = application_fixture.application.clone();
		common::tenant_root(&f, "acme").await;
		aidash_server::authorization::Authorization {
			pool: f.store.pool.clone(),
		}
		.replace(
			"acme",
			0,
			serde_json::from_value(policy(f.config.deployment.as_str())).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
		let credential = common::issued_credential(&f.store, "acme", "alice").await;
		let token = credential["token"].as_str().unwrap().to_owned();
		let credential = credential["credential"]["id"]
			.as_str()
			.unwrap()
			.parse()
			.unwrap();
		let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
		let mut threads = Vec::new();
		for n in 0..10 {
			let thread = f
				.store
				.create_thread(&scope, "alice", &format!("SSE fixture {n}"))
				.await
				.unwrap();
			threads.push(thread.id);
		}
		Fixture {
			_owner: application_fixture,
			streaming_client,
			f,
			url,
			schema,
			app,
			service,
			token,
			credential,
			threads,
		}
	}
	.map(Arc::new)
	.boxed()
	.shared()
}

struct SubscriberTask(tokio::task::JoinHandle<()>);
impl Drop for SubscriberTask {
	fn drop(&mut self) {
		self.0.abort();
	}
}
impl std::future::Future for SubscriberTask {
	type Output = Result<(), tokio::task::JoinError>;
	fn poll(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<Self::Output> {
		std::pin::Pin::new(&mut self.0).poll(cx)
	}
}
type SseSubscription = (tokio::sync::watch::Sender<bool>, SubscriberTask);
#[fixture]
async fn sse_subscription(#[from(sse_fixture)] root: SseFuture) -> SseSubscription {
	let fixture = root.await;
	let (stop, task) = fixture.subscriber().await;
	(stop, SubscriberTask(task))
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn publication_sse_resumes_after_overtaking_commit_without_a_hint(
	#[future(awt)]
	#[from(sse_fixture)]
	#[with(Duration::from_secs(60), Duration::from_secs(30), 128)]
	root: Arc<Fixture>,
) {
	let ws = root.threads[0];
	let store = &root.f.store;
	let deployment = root.f.config.deployment.as_str();
	let start = root.emit(ws, 0).await;
	let mut slow = store.pool.begin_elsewhere(&TEST_FIXTURE).await.unwrap();
	let pending = store
		.event(
			&mut slow,
			Some(ws),
			"thread.updated",
			json!({"id":ws,"number":1}),
		)
		.await
		.unwrap();
	let fast = tokio::time::timeout(Duration::from_secs(3), root.emit(ws, 2))
		.await
		.expect("staging must not serialize other commits");
	let mut stream = root.stream(start.sequence, Some(ws), None).await;
	let (cursor, body) = frame(&mut stream).await;
	assert_eq!(
		(cursor, body),
		(fast.sequence, fast.cloud_event(deployment))
	);
	drop(stream);

	// The browser is disconnected when the earlier writer finally commits.
	// No subscriber, wakeup, or fallback timer can repair a skipped cursor.
	slow.commit().await.unwrap();
	let late =
		test_root(async |outside| store.committed_event(outside, &TEST_FIXTURE, pending).await)
			.await
			.unwrap();
	assert!(late.sequence > cursor);
	let tail = root.emit(ws, 3).await;
	let mut resumed = root.stream(0, Some(ws), Some(&cursor.to_string())).await;
	for expected in [late, tail] {
		assert_eq!(
			frame(&mut resumed).await,
			(expected.sequence, expected.cloud_event(deployment))
		);
	}
	drop(resumed);
	root.finish().await;
}
