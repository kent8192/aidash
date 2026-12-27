#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use common::upstream_fixtures as upstream;
use reinhardt::ServerRouter as Router;
use rstest::fixture;
use upstream::reply;
#[path = "../../execution/tests/support/fixtures.rs"]
mod common;
use aidash_server::semantic::{self, ConfigureIndex, EmbeddingConfig, IndexSpec, VectorConfig};

use common::request;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

struct ControlledContext {
	_fixture: common::ApplicationFixture,
	f: aidash_server::federation::Federation,
	worker: aidash_server::harness::Harness,
	url: String,
	schema: String,
	/// The Task owner's token.
	token: String,
	captured: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
	/// Tool-call responses before the model stops, for Runs that need several inferences.
	tool_rounds: std::sync::Arc<std::sync::atomic::AtomicUsize>,
	model_server: reinhardt::test::fixtures::server::TestServerGuard,
	embedding_server: std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	fault: std::sync::Arc<EmbeddingFault>,
}

mod controlled_context_composition {
	// rstest 0.26.1 does not copy function-level allows onto generated partial_N functions.
	// Each flag selects an independent context shape that tests combine through `#[with]`.
	#![allow(clippy::too_many_arguments)]
	use super::*;
	#[rstest::fixture]
	pub(super) async fn controlled_context(
		#[default(true)] workspace_retrieval: bool,
		#[default(false)] degrade: bool,
		#[from(common::runtime)] _runtime: common::RuntimeFuture,
		#[future(awt)]
		#[from(common::native_application)]
		#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|r| r), _runtime.clone())]
		application_fixture: common::ApplicationFixture,

		#[future(awt)]
		#[from(controlled_context_provider)]
		fixture: ControlledContextProvider,

		#[from(embedding_fault)] fault: std::sync::Arc<EmbeddingFault>,
		#[from(embeddings_router)]
		#[with(fault.clone())]
		_embeddings_router: std::sync::Arc<Router>,
		#[future(awt)]
		#[with(_embeddings_router.clone())]
		embeddings: std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	) -> ControlledContext {
		let captured = fixture.state.captured;
		let tool_rounds = fixture.state.tool_rounds;
		let model_server = fixture.server;

		use aidash_server::domain::qualified_agent;
		let (f, url, schema) = application_fixture.runtime.parts();
		let app = application_fixture.application.clone();

		let endpoint = model_server.url.clone();
		let (mut policy, token, task) =
			common::bootstrap_unassigned(&f, &app, &endpoint, true, false).await;
		let acme = aidash_domain::tenancy::TenantName::new("acme").unwrap();
		let mut agent = aidash_server::database::test_root(async |outside| {
			f.registry.get(outside, &acme, "research", "1.0.0").await
		})
		.await
		.unwrap();
		agent.version = "1.0.1".into();
		agent.binding_normalization = None;
		let mut bindings = vec![];
		if workspace_retrieval {
			let id = "context-thread";
			let kind = "source";
			// Degrade is the default since ADR 0129. This fixture also drives
			// the explicit Outage Wait policy.
			let on_unavailable = if degrade { "degrade" } else { "pause" };
			let entry = json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"Explicit native context"},"config":{"schema_version":1,"source":{"adapter":"workspace_retrieval","on_unavailable":on_unavailable}}});
			aidash_server::database::test_root(async |outside| {
				f.registry
					.register(outside, &acme, serde_json::from_value(entry).unwrap())
					.await
			})
			.await
			.unwrap();
			assert_eq!(
				common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":id,"version":"1.0.0"},"expected_revision":0,"enabled":true}))
				.await
				.0,
				200
			);
			bindings.push(json!({"kind":kind,"target":{"registry_deployment":f.config.deployment,"id":id,"version":"1.0.0"},"narrow":{}}));
		}
		agent.config["bindings"] = json!(bindings);
		aidash_server::database::test_root(async |outside| {
			f.registry.register(outside, &acme, agent).await
		})
		.await
		.unwrap();
		let owner = qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
			"research",
			"1.0.1",
		);
		policy["subjects"][&owner] =
			json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
		assert_eq!(
			common::post(
				&app,
				&common::administrator_token(&f.store.pool).await,
				"/api/authorization/acme",
				json!({"expected_revision":1,"bundle":policy})
			)
			.await
			.0,
			200
		);
		assert_eq!(
			common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.0.1"},"expected_revision":0,"enabled":true}))
			.await
			.0,
			200
		);
		let thread = aidash_server::database::test_root(async |outside| {
			f.store.task(outside, &TEST_FIXTURE, task).await
		})
		.await
		.unwrap()
		.thread_id;
		let embedding_endpoint = embeddings.url.clone();
		// The embedding fixture is a Keyless endpoint on loopback (ADR 0036).
		f.store
			.keyless
			.permit_origin_of(&embedding_endpoint)
			.unwrap();
		let embedding_server = embeddings;
		configure(&f, &token, thread, &spec(&embedding_endpoint), 0).await;
		assert_eq!(
			common::post(
				&app,
				&token,
				&format!("/api/tasks/{task}/claim"),
				json!({"revision":0,"agent":{"id":"research","version":"1.0.1"}})
			)
			.await
			.0,
			200
		);
		let worker = aidash_server::harness::Harness {
			federation: f.for_workers().await.unwrap(),
		};
		worker.worker_once().await.unwrap();
		let report = f
			.store
			.message_record(
				&TEST_FIXTURE,
				thread,
				&owner,
				"A car has a steering wheel.",
				Some("controlled-report"),
			)
			.await
			.unwrap();
		let message = f
			.store
			.message_record(
				&TEST_FIXTURE,
				thread,
				"human",
				"Vehicle safety",
				Some("controlled-message"),
			)
			.await
			.unwrap();
		for (key, source) in [
			(
				"memory",
				json!({"kind":"memory","text":"A car carries passengers."}),
			),
			("report", json!({"kind":"message","id":report.id})),
			("message", json!({"kind":"message","id":message.id})),
		] {
			let (status, entry) = common::post(
				&app,
				&token,
				&format!("/api/threads/{thread}/semantic/entries"),
				json!({"key":key,"expected_revision":0,"source":source,"metadata":{}}),
			)
			.await;
			assert_eq!(status, 200, "source: {entry}");
		}
		semantic::worker::sweep(&f.store).await.unwrap();
		ControlledContext {
			_fixture: application_fixture,
			f,
			worker,
			url,
			schema,
			token,
			captured,
			tool_rounds,
			model_server,
			embedding_server,
			fault,
		}
	}
}
use controlled_context_composition::controlled_context;

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn automatic_semantic_context_respects_the_thread_retrieval_source(
	#[case] workspace_retrieval: bool,
	#[future(awt)]
	#[with(workspace_retrieval)]
	controlled_context: ControlledContext,
) {
	let fixture = controlled_context;
	fixture.worker.worker_once().await.unwrap();
	let contexts = fixture.captured.lock().unwrap().clone();
	assert_eq!(
		contexts.len(),
		1,
		"run: {:?}",
		aidash_server::database::test_root(async |outside| fixture
			.f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()[0]
	);
	let semantic = &contexts[0]["snapshot"]["semantic_memory"]["thread"];
	if !workspace_retrieval {
		assert!(semantic.is_null(), "disabled retrieval: {semantic}");
	} else {
		let mut kinds: Vec<_> = semantic["matches"]
			.as_array()
			.unwrap()
			.iter()
			.map(|m| m["source"]["kind"].as_str().unwrap())
			.collect();
		kinds.sort();
		assert_eq!(kinds, ["message", "message"], "semantic: {semantic}");
	}
	fixture.worker.federation.store.pool.close().await;
	fixture.worker.federation.store.control_pool.close().await;
	drop(fixture.model_server);
	drop(fixture.embedding_server);
	dispose(fixture.f, &fixture.url, &fixture.schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn on_demand_memory_does_not_leak_through_an_always_thread_source(
	#[future(awt)]
	#[with(true, false)]
	controlled_context: ControlledContext,
) {
	let fixture = controlled_context;
	fixture.worker.worker_once().await.unwrap();
	let contexts = fixture.captured.lock().unwrap().clone();
	assert_eq!(contexts.len(), 1);
	let matches = contexts[0]["snapshot"]["semantic_memory"]["thread"]["matches"]
		.as_array()
		.expect("thread result remains available");
	let mut kinds = matches
		.iter()
		.map(|item| item["source"]["kind"].as_str().unwrap())
		.collect::<Vec<_>>();
	kinds.sort();
	assert_eq!(kinds, ["message", "message"]);
	fixture.worker.federation.store.pool.close().await;
	fixture.worker.federation.store.control_pool.close().await;
	drop(fixture.model_server);
	drop(fixture.embedding_server);
	dispose(fixture.f, &fixture.url, &fixture.schema).await;
}

/// Why automatic semantic retrieval cannot answer during a Run's step.
#[derive(Debug, Clone, Copy)]
enum Unavailable {
	/// The embedding provider answers HTTP 503.
	ProviderStatus,
	/// The embedding provider no longer accepts connections.
	ProviderTransport,
	/// The embedding provider accepts the request and never answers in time.
	ProviderTimeout,
	/// The vector backend holds none of the indexed points.
	VectorBackend,
}

/// Issue #233: a local Run in a Thread whose index has `auto_context`
/// enabled treats unavailable semantic retrieval as a typed, transient
/// `unavailable` semantic failure, like a required-Home Run. The step stops
/// before inference and retries with a persisted delay; the Run and its Task
/// are not failed.
#[rstest::rstest]
#[case::provider_status(Unavailable::ProviderStatus)]
#[case::provider_transport(Unavailable::ProviderTransport)]
#[case::provider_timeout(Unavailable::ProviderTimeout)]
#[case::vector_backend(Unavailable::VectorBackend)]
#[tokio::test]
async fn local_auto_context_semantic_outage_is_a_typed_transient_failure_for_every_cause(
	#[case] unavailable: Unavailable,
	#[future(awt)]
	#[with(true, false)]
	controlled_context: ControlledContext,
) {
	use aidash_server::domain::{RunState, TaskStatus, WaitingState};
	let mut fixture = controlled_context;
	let mut embedding_server = Some(fixture.embedding_server);
	// Indexing already called the provider; only calls after this point belong to the step.
	let indexed = fixture.fault.requests();
	let query_calls = match unavailable {
		Unavailable::ProviderStatus => {
			fixture.fault.set(Fault::Unavailable);
			1
		}
		Unavailable::ProviderTimeout => {
			fixture.fault.set(Fault::Hang);
			1
		}
		Unavailable::ProviderTransport => {
			let server = std::sync::Arc::into_inner(embedding_server.take().unwrap())
				.expect("the test owns the embedding provider");
			let address = server.url.trim_start_matches("http://").to_owned();
			drop(server);
			// The guard closes its listener asynchronously; wait until connections are refused.
			while tokio::net::TcpStream::connect(&address).await.is_ok() {
				tokio::task::yield_now().await;
			}
			// Indexing left keep-alive sockets in the shared client pools; fresh
			// clients can only open new connections, so the step observes the
			// refusal. Embeddings use the Keyless-aware provider client pair.
			let store = &mut fixture.worker.federation.store;
			store.semantic_client = semantic::backend::client().unwrap();
			store.provider_clients = semantic::backend::clients().unwrap();
			0
		}
		Unavailable::VectorBackend => {
			let mut connection = fixture
				.worker
				.federation
				.store
				.pool
				.begin(&TEST_FIXTURE)
				.await
				.unwrap();
			aidash_server::database::native::query(
				&reinhardt::query::Query::delete()
					.from_table(reinhardt::query::Alias::new("semantic_vectors"))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.execute(&mut *connection)
			.await
			.unwrap();
			connection.commit().await.unwrap();
			// Point presence is checked before the query is embedded.
			0
		}
	};

	// Act: the step that requests semantic context before inference.
	assert!(fixture.worker.worker_once().await.unwrap());
	let run = aidash_server::database::test_root(async |outside| {
		fixture.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);

	// Assert: a scheduled retry with the typed transient reason, no inference.
	assert_eq!(
		fixture.fault.requests() - indexed,
		query_calls,
		"{unavailable:?}"
	);
	assert!(
		fixture.captured.lock().unwrap().is_empty(),
		"{unavailable:?}"
	);
	assert_eq!(run.control.as_str(), "ACTIVE", "{unavailable:?}");
	let retry = run.recovery.retry.as_ref().expect("a scheduled retry");
	assert_eq!(retry.count, 1, "{unavailable:?}");
	assert!(retry.at > chrono::Utc::now(), "{unavailable:?}");
	// Missing vector points are retried the same way but typed apart: the
	// index needs repair, so they pause after the retries instead of waiting
	// (ADR 0059, ADR 0129).
	let (reason, message) = if matches!(unavailable, Unavailable::VectorBackend) {
		(
			"index_repair",
			"The semantic index is missing vector points and needs repair",
		)
	} else {
		(
			"unavailable",
			"The semantic backend is temporarily unavailable",
		)
	};
	assert_eq!(
		serde_json::to_value(run.recovery.semantic_reason).unwrap(),
		reason,
		"{unavailable:?}"
	);
	assert_eq!(run.causes.wait_detail(), Some(message), "{unavailable:?}");
	assert!(
		!matches!(
			&run.state,
			RunState::Waiting(wait) if matches!(**wait, WaitingState::FailureDelivery { .. })
		),
		"{unavailable:?}: {:?}",
		run.state
	);
	assert_ne!(
		aidash_server::database::test_root(async |outside| fixture
			.f
			.store
			.task(outside, &TEST_FIXTURE, run.task_id)
			.await)
		.await
		.unwrap()
		.status,
		TaskStatus::Failed,
		"{unavailable:?}"
	);

	fixture.worker.federation.store.pool.close().await;
	fixture.worker.federation.store.control_pool.close().await;
	drop(fixture.model_server);
	drop(embedding_server);
	dispose(fixture.f, &fixture.url, &fixture.schema).await;
}

/// Issue #233, ADR 0129: after the bounded retry a local Run whose Thread
/// source waits (`on_unavailable: pause`) enters an Outage Wait instead of a
/// pause, keeps its Task, and goes on to inference by itself once the provider
/// answers (or the index completes) and the wait wakes. No person resumes it.
#[rstest::rstest]
#[case::provider_outage(false)]
#[case::pending_index(true)]
#[tokio::test]
async fn local_semantic_outage_waits_after_bounded_retry_and_goes_on_when_the_provider_recovers(
	#[case] pending_entry: bool,
	#[future(awt)]
	#[with(true, false)]
	controlled_context: ControlledContext,
) {
	use aidash_server::domain::{RunState, TaskStatus, WaitingState};
	let fixture = controlled_context;
	if pending_entry {
		add_pending_thread_entry(&fixture).await;
	} else {
		fixture.fault.set(Fault::Unavailable);
	}
	let mut run_id = None;
	for failure in 1..=6 {
		assert!(
			fixture.worker.worker_once().await.unwrap(),
			"attempt {failure}"
		);
		let run = aidash_server::database::test_root(async |outside| {
			fixture.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0);
		run_id = Some(run.id);
		assert!(
			fixture.captured.lock().unwrap().is_empty(),
			"attempt {failure}"
		);
		let reason = serde_json::to_value(run.recovery.semantic_reason).unwrap();
		if failure < 6 {
			assert_eq!(run.control.as_str(), "ACTIVE", "{run:?}");
			assert_eq!(reason, "unavailable", "{run:?}");
			let retry = run.recovery.retry.as_ref().unwrap();
			assert_eq!(retry.count, failure, "{run:?}");
			assert!(retry.at > chrono::Utc::now(), "{run:?}");
			// Advance only the persisted deadline after checking that the
			// production path saved a delay and kept its failure counter.
			advance_retry(&fixture, run.id).await;
		} else {
			assert_eq!(run.control.as_str(), "ACTIVE", "{run:?}");
			// The Run retries by itself while it waits, so management offers
			// only `wait`; `retries_exhausted` comes at the bound (ADR 0129).
			assert_eq!(reason, "unavailable", "{run:?}");
			assert!(run.recovery.semantic_outage_retries_exhausted(), "{run:?}");
			assert!(run.recovery.retry.is_none(), "{run:?}");
			assert!(
				matches!(&run.state, RunState::Waiting(wait)
					if matches!(wait.as_ref(), WaitingState::Outage { service, .. } if service == "Semantic context")),
				"{run:?}"
			);
			assert_ne!(
				aidash_server::database::test_root(async |outside| fixture
					.f
					.store
					.task(outside, &TEST_FIXTURE, run.task_id)
					.await)
				.await
				.unwrap()
				.status,
				TaskStatus::Failed
			);
		}
	}

	let run_id = run_id.unwrap();
	let (status, management) = common::get(
		&fixture._fixture.application,
		&fixture.token,
		&format!("/api/executions/{run_id}/management"),
	)
	.await;
	assert_eq!(status, 200, "{management}");
	assert_eq!(management["semantic_recovery"]["actions"], json!(["wait"]));

	fixture.fault.clear();
	if pending_entry {
		aidash_server::semantic::worker::sweep(&fixture.f.store)
			.await
			.unwrap();
	}
	// The wait wakes at its next check; nobody resumes the Run.
	advance_outage_wake(&fixture, run_id).await;
	run_to_inference(&fixture, 1).await;
	let run = aidash_server::database::test_root(async |outside| {
		fixture.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.control.as_str(), "ACTIVE", "{run:?}");
	assert!(run.recovery.outage.is_none(), "{run:?}");
	let contexts = fixture.captured.lock().unwrap().clone();
	assert_eq!(contexts.len(), 1, "the woken step reaches inference");
	assert!(
		contexts[0]["snapshot"]["semantic_memory"]["thread"]["matches"]
			.as_array()
			.is_some_and(|matches| !matches.is_empty()),
		"the resumed step carries semantic context: {}",
		contexts[0]
	);

	fixture.worker.federation.store.pool.close().await;
	fixture.worker.federation.store.control_pool.close().await;
	drop(fixture.model_server);
	drop(fixture.embedding_server);
	dispose(fixture.f, &fixture.url, &fixture.schema).await;
}

/// Add a visible Thread source without running the indexer. A healthy
/// provider alone cannot make this entry READY; indexing must finish first.
async fn add_pending_thread_entry(fixture: &ControlledContext) {
	let run = aidash_server::database::test_root(async |outside| {
		fixture.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	let message = fixture
		.f
		.store
		.message_record(
			&TEST_FIXTURE,
			run.thread_id,
			"alice",
			"Newly written vehicle maintenance knowledge.",
			Some("pending-semantic-entry"),
		)
		.await
		.unwrap();
	let (status, entry) = common::post(&fixture._fixture.application, &fixture.token, &format!("/api/threads/{}/semantic/entries", run.thread_id), json!({"key":"pending-entry","expected_revision":0,"source":{"kind":"message","id":message.id},"metadata":{}})).await;
	assert_eq!(status, 200, "{entry}");
	assert_eq!(entry["state"], "PENDING", "{entry}");
}

/// Make a scheduled retry due now, leaving its counter and reason as the
/// production path persisted them.
async fn advance_retry(fixture: &ControlledContext, run: Uuid) {
	sqlx::query(
		&reinhardt::query::Query::update()
			.table(reinhardt::query::Alias::new("task_executions"))
			.value_expr(
				reinhardt::query::Alias::new("pending"),
				Expr::cust(
					"JSONB_SET(pending, '{recovery,retry,at}', TO_JSONB(CLOCK_TIMESTAMP()))",
				),
			)
			.and_where(SimpleExpr::CustomWithExpr(
				"(id=? AND SET_CONFIG('aidash.input_ledger_worker','true',true)='true')".to_owned(),
				vec![Expr::value(run).into()],
			))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.execute(fixture.f.store.pool.fixture_driver())
	.await
	.unwrap();
}

/// Make an Outage Wait's next check due now, leaving what it tracks as the
/// production path persisted it.
async fn advance_outage_wake(fixture: &ControlledContext, run: Uuid) {
	sqlx::query(
		&reinhardt::query::Query::update()
			.table(reinhardt::query::Alias::new("task_executions"))
			.value_expr(
				reinhardt::query::Alias::new("pending"),
				Expr::cust("JSONB_SET(pending, '{data,wake_at}', TO_JSONB(CLOCK_TIMESTAMP()))"),
			)
			.and_where(SimpleExpr::CustomWithExpr(
				"(id=? AND SET_CONFIG('aidash.input_ledger_worker','true',true)='true')".to_owned(),
				vec![Expr::value(run).into()],
			))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.execute(fixture.f.store.pool.fixture_driver())
	.await
	.unwrap();
}

/// Run the worker until the model has received `count` requests.
async fn run_to_inference(fixture: &ControlledContext, count: usize) {
	for _ in 0..40 {
		if fixture.captured.lock().unwrap().len() >= count {
			return;
		}
		fixture.worker.worker_once().await.unwrap();
	}
	panic!(
		"model request {count} never arrived: {:?}",
		aidash_server::database::test_root(async |outside| fixture
			.f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()[0]
	);
}

/// The `semantic_memory` a Native model request carried in its current step.
fn request_semantic_memory(fixture: &ControlledContext, request: usize) -> Value {
	let contexts = fixture.captured.lock().unwrap();
	contexts[request - 1]["snapshot"]["semantic_memory"].clone()
}

/// Issue #236: a local Run reuses its semantic retrieval while its
/// Retrieval Key holds (ADR 0020), so an embedding outage after the first
/// retrieval does not touch the steps that reuse it. A Run message sent during
/// the outage changes the key's query inputs; only the step that then needs a
/// new retrieval follows the outage policy (#233). Once the provider recovers,
/// the retry retrieves under the new key and the next step reuses it.
#[rstest::rstest]
#[case::run_message(false)]
#[case::pending_entry(true)]
#[tokio::test]
async fn local_run_keeps_reusing_its_retrieval_through_an_embedding_outage(
	#[case] pending_entry: bool,
	#[future(awt)]
	#[with(true, false)]
	controlled_context: ControlledContext,
) {
	use aidash_server::domain::TaskStatus;
	let fixture = controlled_context;
	fixture
		.tool_rounds
		.store(4, std::sync::atomic::Ordering::Release);
	let run = || async {
		aidash_server::database::test_root(async |outside| {
			fixture.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0)
	};

	// Arrange: the first step retrieves while the provider is healthy.
	let healthy = fixture.fault.requests();
	run_to_inference(&fixture, 1).await;
	assert_eq!(
		fixture.fault.requests() - healthy,
		1,
		"step 1 embeds its query"
	);
	let retrieved = request_semantic_memory(&fixture, 1);
	assert!(
		retrieved["thread"]["matches"]
			.as_array()
			.is_some_and(|matches| !matches.is_empty()),
		"step 1 carries semantic context: {retrieved}"
	);

	// Act: the provider goes down; the next steps keep the same Retrieval Key.
	fixture.fault.set(Fault::Unavailable);
	let outage = fixture.fault.requests();
	for step in 2..=3 {
		run_to_inference(&fixture, step).await;
		// Assert: the reuse reaches inference with the same bytes, untouched.
		assert_eq!(
			request_semantic_memory(&fixture, step),
			retrieved,
			"step {step}"
		);
		let current = run().await;
		assert_eq!(
			current.control.as_str(),
			"ACTIVE",
			"step {step}: {current:?}"
		);
		assert!(current.recovery.retry.is_none(), "step {step}: {current:?}");
		assert!(
			serde_json::to_value(current.recovery.semantic_reason)
				.unwrap()
				.is_null(),
			"step {step}: {current:?}"
		);
	}
	assert_eq!(fixture.fault.requests(), outage, "a reuse embeds nothing");

	// A pending entry changes the corpus, just as a Run message changes the query.
	if pending_entry {
		add_pending_thread_entry(&fixture).await;
	} else {
		let (status, body) = common::post(
			&fixture._fixture.application,
			&fixture.token,
			&format!("/api/executions/{}/message", run().await.id),
			json!({"content":"Also cover vehicle maintenance."}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	for _ in 0..40 {
		if run().await.recovery.retry.is_some() {
			break;
		}
		fixture.worker.worker_once().await.unwrap();
	}

	// Assert: the step that needs a new retrieval follows the outage policy.
	let paused = run().await;
	let retry = paused.recovery.retry.as_ref().unwrap_or_else(|| {
		panic!(
			"a scheduled retry; inferences={}, embeddings since outage={}, run={paused:?}",
			fixture.captured.lock().unwrap().len(),
			fixture.fault.requests() - outage,
		)
	});
	assert_eq!(retry.count, 1, "{paused:?}");
	assert_eq!(
		serde_json::to_value(paused.recovery.semantic_reason).unwrap(),
		"unavailable"
	);
	assert_eq!(paused.control.as_str(), "ACTIVE");
	assert_eq!(fixture.captured.lock().unwrap().len(), 3, "no inference");
	assert_eq!(
		fixture.fault.requests() - outage,
		usize::from(!pending_entry),
		"incomplete indexing makes no provider call"
	);
	assert_ne!(
		aidash_server::database::test_root(async |outside| fixture
			.f
			.store
			.task(outside, &TEST_FIXTURE, paused.task_id)
			.await)
		.await
		.unwrap()
		.status,
		TaskStatus::Failed
	);

	// Act: the provider recovers and the retry is due.
	fixture.fault.clear();
	if pending_entry {
		aidash_server::semantic::worker::sweep(&fixture.f.store)
			.await
			.unwrap();
	}
	advance_retry(&fixture, paused.id).await;
	let recovered = fixture.fault.requests();
	run_to_inference(&fixture, 4).await;
	// Assert: the retry retrieves under the new key, and the next step reuses it.
	assert_eq!(
		fixture.fault.requests() - recovered,
		1,
		"the retry embeds its query"
	);
	assert!(run().await.recovery.retry.is_none());
	let refreshed = request_semantic_memory(&fixture, 4);
	run_to_inference(&fixture, 5).await;
	assert_eq!(
		fixture.fault.requests() - recovered,
		1,
		"step 5 reuses step 4"
	);
	assert_eq!(request_semantic_memory(&fixture, 5), refreshed);

	fixture.worker.federation.store.pool.close().await;
	fixture.worker.federation.store.control_pool.close().await;
	drop(fixture.model_server);
	drop(fixture.embedding_server);
	dispose(fixture.f, &fixture.url, &fixture.schema).await;
}

/// Issue #234 (ADR 0059): an opted-in thread source degrades after the
/// bounded retry. The step reaches inference with the typed marker, records the
/// degraded step and emits `execution.semantic_degraded`. Missing vector points need
/// repair, so they still pause even with the opt-in.
#[rstest::rstest]
#[case::embedding_outage(true)]
#[case::missing_points(false)]
#[tokio::test]
async fn an_opted_in_local_thread_outage_degrades_after_the_bounded_retry(
	#[case] embedding_outage: bool,
	#[future(awt)]
	#[with(true, true)]
	controlled_context: ControlledContext,
) {
	let fixture = controlled_context;
	if embedding_outage {
		fixture.fault.set(Fault::Unavailable);
	} else {
		let mut connection = fixture
			.worker
			.federation
			.store
			.pool
			.begin(&TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::native::query(
			&reinhardt::query::Query::delete()
				.from_table(reinhardt::query::Alias::new("semantic_vectors"))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(&mut *connection)
		.await
		.unwrap();
		connection.commit().await.unwrap();
	}
	for attempt in 1..=6 {
		assert!(
			fixture.worker.worker_once().await.unwrap(),
			"attempt {attempt}"
		);
		let run = aidash_server::database::test_root(async |outside| {
			fixture.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0);
		if attempt < 6 {
			assert!(
				fixture.captured.lock().unwrap().is_empty(),
				"attempt {attempt}"
			);
			assert_eq!(
				run.recovery.retry.as_ref().unwrap().count,
				attempt,
				"{run:?}"
			);
			advance_retry(&fixture, run.id).await;
			continue;
		}
		if !embedding_outage {
			assert!(fixture.captured.lock().unwrap().is_empty());
			assert_eq!(run.control.as_str(), "PAUSED", "{run:?}");
			assert_eq!(
				serde_json::to_value(run.recovery.semantic_reason).unwrap(),
				"retries_exhausted"
			);
			assert!(run.recovery.degraded.is_empty(), "{run:?}");
			continue;
		}
		let contexts = fixture.captured.lock().unwrap().clone();
		assert_eq!(
			contexts.len(),
			1,
			"the degraded step reaches inference: {run:?}"
		);
		let semantic = &contexts[0]["snapshot"]["semantic_memory"];
		assert_eq!(
			semantic.get("thread").unwrap_or(semantic),
			&json!({"status":"unavailable","cause":"embedding_provider"}),
			"{}",
			contexts[0]
		);
		assert_ne!(run.control.as_str(), "PAUSED", "{run:?}");
		assert_eq!(run.recovery.degraded.count, 1, "{run:?}");
		assert_eq!(
			serde_json::to_value(&run.recovery.degraded.recent).unwrap(),
			json!([{"step":0,"cause":"embedding_provider"}])
		);
		let events = aidash_server::database::test_root(async |outside| {
			fixture
				.f
				.store
				.events(outside, &TEST_FIXTURE, 0, Some(run.thread_id), 500)
				.await
		})
		.await
		.unwrap();
		let degraded = events
			.iter()
			.find(|event| event.kind == "execution.semantic_degraded")
			.expect("execution.semantic_degraded");
		assert_eq!(degraded.data["cause"], "embedding_provider");
		assert_eq!(degraded.data["run_id"], json!(run.id));
	}

	fixture.worker.federation.store.pool.close().await;
	fixture.worker.federation.store.control_pool.close().await;
	drop(fixture.model_server);
	drop(fixture.embedding_server);
	dispose(fixture.f, &fixture.url, &fixture.schema).await;
}

/// A budget skip is not evidence that a previously unavailable index recovered.
#[rstest::rstest]
#[tokio::test]
async fn a_skipped_thread_read_keeps_the_durable_outage(
	#[future(awt)]
	#[with(true, true)]
	controlled_context: ControlledContext,
) {
	let fixture = controlled_context;
	let worker = Uuid::new_v4();
	let mut run = fixture
		.f
		.store
		.lease_run(worker, 30)
		.await
		.unwrap()
		.unwrap();
	run.recovery.degraded.record(
		run.step,
		aidash_domain::semantic::degraded::OutageCause::EmbeddingProvider,
	);
	fixture
		.f
		.store
		.save_run(
			&TEST_FIXTURE,
			&run,
			worker,
			aidash_domain::run_state::RunEventKind::SemanticDegraded,
		)
		.await
		.unwrap();
	fixture
		.f
		.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	let mut limited = spec(&fixture.embedding_server.url);
	limited.max_result_tokens = 128;
	limited.embedding.model = "m".repeat(256);
	limited.embedding.model_version = "v".repeat(128);
	configure(&fixture.f, &fixture.token, run.thread_id, &limited, 1).await;
	let calls = fixture.fault.requests();
	assert!(fixture.worker.worker_once().await.unwrap());
	let saved = aidash_server::database::test_root(async |outside| {
		fixture.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(
		fixture.fault.requests(),
		calls,
		"the budget skip must not query the provider"
	);
	assert!(
		saved.recovery.degraded.outage,
		"a skipped retrieval cannot recover the outage"
	);
	assert_eq!(
		fixture.captured.lock().unwrap().len(),
		1,
		"the optional thread slot still allows inference"
	);
	fixture.worker.federation.store.pool.close().await;
	fixture.worker.federation.store.control_pool.close().await;
	drop(fixture.model_server);
	drop(fixture.embedding_server);
	dispose(fixture.f, &fixture.url, &fixture.schema).await;
}

/// Issue #233: a rejected key (HTTP 401–403) or a response that breaks the
/// approved contract is not an outage. The local Run pauses at once with its
/// own typed reason and schedules no retry.
#[rstest::rstest]
#[case::key_rejected(Fault::Rejected, "configuration")]
#[case::provider_contract(Fault::Malformed, "provider_contract")]
#[tokio::test]
async fn local_semantic_key_rejection_and_contract_violation_pause_without_retry(
	#[case] fault: Fault,
	#[case] reason: &str,
	#[future(awt)]
	#[with(true, false)]
	controlled_context: ControlledContext,
) {
	use aidash_server::domain::TaskStatus;
	let fixture = controlled_context;
	let indexed = fixture.fault.requests();
	fixture.fault.set(fault);

	assert!(fixture.worker.worker_once().await.unwrap());
	let run = aidash_server::database::test_root(async |outside| {
		fixture.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);

	assert_eq!(fixture.fault.requests() - indexed, 1, "{reason}");
	assert!(fixture.captured.lock().unwrap().is_empty(), "{reason}");
	assert_eq!(run.control.as_str(), "PAUSED", "{run:?}");
	assert!(run.recovery.retry.is_none(), "{run:?}");
	assert_eq!(
		serde_json::to_value(run.recovery.semantic_reason).unwrap(),
		reason
	);
	assert_ne!(
		aidash_server::database::test_root(async |outside| fixture
			.f
			.store
			.task(outside, &TEST_FIXTURE, run.task_id)
			.await)
		.await
		.unwrap()
		.status,
		TaskStatus::Failed
	);

	fixture.worker.federation.store.pool.close().await;
	fixture.worker.federation.store.control_pool.close().await;
	drop(fixture.model_server);
	drop(fixture.embedding_server);
	dispose(fixture.f, &fixture.url, &fixture.schema).await;
}

/// How the fixture embedding provider fails; it answers normally until one is set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
	/// HTTP 503 from the provider.
	Unavailable = 1,
	/// The provider accepts the request and never answers within the client timeout.
	Hang = 2,
	/// HTTP 401: the provider rejects the configured key.
	Rejected = 3,
	/// HTTP 200 with a body that is not an embedding response.
	Malformed = 4,
	/// The provider has accepted this input. The test controls response delivery.
	Delayed = 5,
}
#[derive(Default)]
struct EmbeddingFault {
	accepted: tokio::sync::Notify,
	release: tokio::sync::Notify,
	mode: std::sync::atomic::AtomicU8,
	requests: std::sync::atomic::AtomicUsize,
}
impl EmbeddingFault {
	fn set(&self, fault: Fault) {
		self.mode
			.store(fault as u8, std::sync::atomic::Ordering::Release);
	}
	fn clear(&self) {
		self.mode.store(0, std::sync::atomic::Ordering::Release);
	}
	fn requests(&self) -> usize {
		self.requests.load(std::sync::atomic::Ordering::Acquire)
	}
}
fn spec(endpoint: &str) -> IndexSpec {
	IndexSpec {
		embedding: EmbeddingConfig {
			provider: "openai_compatible".into(),
			endpoint: format!("{endpoint}/v1"),
			provider_credential: None,
			model: "fixture".into(),
			model_version: "1".into(),
			dimensions: 3,
			inputs: [aidash_domain::semantic::EmbeddingInputKind::Text]
				.into_iter()
				.collect(),
		},
		vector: VectorConfig {
			provider: "postgres".into(),
			endpoint: "local".into(),
			credential_env: None,
		},
		enabled: true,
		auto_context: true,
		max_sources: 64,
		max_results: 10,
		max_result_tokens: 4096,
		max_input_bytes: 8192,
		max_image_bytes: 8 * 1024 * 1024,
		max_images: 256,
	}
}
fn configure_request(spec: &IndexSpec, expected_revision: i64) -> Value {
	let mut options = serde_json::to_value(spec).unwrap();
	options.as_object_mut().unwrap().remove("embedding");
	json!({"expected_revision": expected_revision, "spec": options})
}
async fn configure(
	f: &aidash_server::federation::Federation,
	token: &str,
	thread: Uuid,
	spec: &IndexSpec,
	revision: i64,
) -> Value {
	// The provider-under-test uses a deliberately isolated configuration.
	// HTTP index settings always derive their model from the Tenant.
	let actor = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.store.pool.clone(),
		}
		.authenticate(outside, token)
		.await
	})
	.await
	.unwrap();
	serde_json::to_value(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			semantic::service::configure(
				outside,
				&f.store,
				&actor,
				thread,
				ConfigureIndex {
					expected_revision: revision,
					spec: spec.clone(),
				},
			)
			.await
		}))
		.await
		.unwrap(),
	)
	.unwrap()
}

async fn put(
	app: &common::TestApplication,
	token: &str,
	thread: Uuid,
	key: &str,
	text: &str,
	revision: i64,
) -> Value {
	let (status,entry)=common::post(app, token, &format!("/api/threads/{thread}/semantic/entries"), json!({"key":key,"source":{"kind":"memory","text":text},"expected_revision":revision,"metadata":{"topic":"public"}})).await;
	assert_eq!(status, 200, "{entry}");
	entry
}
async fn search(app: &common::TestApplication, token: &str, thread: Uuid) -> (u16, Value) {
	common::post(
		app,
		token,
		&format!("/api/threads/{thread}/semantic/search"),
		json!({"query":"vehicle","limit":1,"max_tokens":2048}),
	)
	.await
}
async fn dispose(f: aidash_server::federation::Federation, url: &str, schema: &str) {
	let rows: Vec<(String, Value)> = sqlx::query_as(
		&reinhardt::query::Query::select()
			.expr(reinhardt::query::SimpleExpr::from(
				reinhardt::query::Expr::col(reinhardt::query::Alias::new("collection")),
			))
			.expr(reinhardt::query::SimpleExpr::from(
				reinhardt::query::Expr::col(reinhardt::query::Alias::new("vector")),
			))
			.from(reinhardt::query::Alias::new("semantic_collections"))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_all(f.store.pool.fixture_driver())
	.await
	.unwrap();
	for (collection, config) in rows {
		semantic::backend::delete_collection(
			&f.store,
			&serde_json::from_value(config).unwrap(),
			&collection,
		)
		.await
		.unwrap();
	}
	common::cleanup(f, url, schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn semantic_search_accounts_for_provenance_before_calling_the_provider(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	let provider = MockServiceWorker::new();
	provider.handle(
		rest::post("/v1/embeddings").respond(MockResponse::json(json!({
			"model":"fixture","data":[{"index":0,"embedding":[1.0,0.0,0.0]}],
			"usage":{"prompt_tokens":1,"total_tokens":1}
		}))),
	);
	provider.start().await;
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let endpoint = provider.url();
	let (_, token, task) = common::bootstrap(&f, &app, &endpoint).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	configure(&f, &token, thread, &spec(&endpoint), 0).await;
	let text = "Index this passage. ".repeat(60);
	let entry = put(&app, &token, thread, "passage", &text, 0).await;
	semantic::worker::sweep(&f.store).await.unwrap();
	let path = format!("/api/threads/{thread}/semantic/search");
	let queries = || {
		provider
			.calls_to("/v1/embeddings")
			.all()
			.into_iter()
			.filter(|call| call.body_json::<Value>().unwrap()["input"] == "vehicle")
			.count()
	};
	let (status, refused) = common::post(
		&app,
		&token,
		&path,
		json!({"query":"vehicle","limit":1,"max_tokens":1}),
	)
	.await;
	assert_eq!(status, 400, "{refused}");
	assert!(
		refused.to_string().contains("cannot hold provenance"),
		"{refused}"
	);
	assert_eq!(queries(), 0);

	let (status, full) = search(&app, &token, thread).await;
	assert_eq!(status, 200, "{full}");
	assert_eq!(full["matches"][0]["entry_id"], entry["id"]);
	assert_eq!(full["matches"][0]["text"], text);
	let budget = full["estimated_tokens"].as_u64().unwrap() - 32;
	let (status, limited) = common::post(
		&app,
		&token,
		&path,
		json!({"query":"vehicle","limit":1,"max_tokens":budget}),
	)
	.await;
	assert_eq!(status, 200, "{limited}");
	assert_eq!(limited["truncated"], true);
	assert_eq!(limited["matches"], json!([]));
	assert!(limited["estimated_tokens"].as_u64().unwrap() <= budget);
	assert_eq!(queries(), 2);
	dispose(f, &url, &schema).await;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwitchScenario {
	Normal,
	LostReply,
	CompetingAnswers,
	Delayed,
}

#[rstest::rstest]
#[case::normal(SwitchScenario::Normal)]
#[case::lost_paid_reply(SwitchScenario::LostReply)]
#[case::delayed_provider_releases_job(SwitchScenario::Delayed)]
#[case::competing_answers_after_admin_turnover(SwitchScenario::CompetingAnswers)]
#[tokio::test]
async fn tenant_embedding_switch_preserves_search_until_the_replacement_is_ready(
	#[case] scenario: SwitchScenario,
	#[from(embedding_fault)] fault: Arc<EmbeddingFault>,
	#[from(embeddings_router)]
	#[with(fault.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,
	#[future(awt)]
	#[with(_router.clone())]
	embeddings: std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let (mut policy, token, task) = common::bootstrap(&f, &app, &embeddings.url).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let config = spec(&embeddings.url);
	for (version, model_version) in [("1.0.0", "1"), ("2.0.0", "2")] {
		let mut embedding = config.embedding.clone();
		embedding.model_version = model_version.into();
		let entry = json!({
			"id":"switch-model", "version":version, "kind":"embedding",
			"name":{"en":"Switch model"}, "description":{"en":"Local embedding fixture"},
			"config":embedding,
		});
		aidash_server::database::test_root(async |outside| {
			f.registry
				.register(outside, &tenant, serde_json::from_value(entry).unwrap())
				.await
		})
		.await
		.unwrap();
	}
	let mut admin = common::BrowserMapping::new(&f, "acme", "alice").await;
	let path = "/api/tenants/acme/embedding-settings";
	let old = json!({"id":"switch-model", "version":"1.0.0"});
	let replacement = json!({"id":"switch-model", "version":"2.0.0"});
	let (status, initial) = admin.send("GET", path, Value::Null).await;
	assert_eq!(status, 200, "{initial}");
	assert_eq!(
		initial["settings"]["active"],
		json!({"id":"aidash.embedding","version":"1.0.0"})
	);
	policy["subjects"]["viewer"] = json!({"kind":"user"});
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"viewer-settings-denial", "effect":"deny", "subjects":{"ids":["viewer"]},
		"actions":["tenant.update"], "resources":{"kinds":["tenant"]},
	}));
	// Replace the policy at the revision it holds now, as bootstrap does.
	let revision: i64 =
		sqlx::query_scalar("SELECT revision FROM authorization_bundles WHERE tenant = 'acme'")
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	let (status, updated_policy) = common::post(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":revision,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{updated_policy}");
	let policy_revision = revision + 1;
	let viewer = common::BrowserMapping::new(&f, "acme", "viewer").await;
	assert_eq!(viewer.send("GET", path, Value::Null).await.0, 403);
	assert_eq!(
		viewer
			.send(
				"PUT",
				path,
				json!({"embedding":old,"expected_revision":0,"confirm":true})
			)
			.await
			.0,
		403
	);
	let (status, selected) = admin
		.send(
			"PUT",
			path,
			json!({"embedding":old,"expected_revision":0,"confirm":true}),
		)
		.await;
	assert_eq!(status, 200, "{selected}");
	assert_eq!(selected["settings"]["active"], old);
	let (status, index) = request(
		&app,
		&token,
		"POST",
		&format!("/api/threads/{thread}/semantic/index"),
		configure_request(&config, 0),
	)
	.await;
	assert_eq!(status, 200, "{index}");
	let entry = put(&app, &token, thread, "cars", "A car carries passengers.", 0).await;
	semantic::worker::sweep(&f.store).await.unwrap();

	let revision = selected["settings"]["revision"].clone();
	let (status, preview) = admin
		.send(
			"PUT",
			path,
			json!({"embedding":replacement,"expected_revision":revision}),
		)
		.await;
	assert_eq!(status, 200, "{preview}");
	assert_eq!(
		preview["estimate"],
		json!({"thread_indexes":1,"thread_entries":1,"drive_files":0})
	);
	assert_eq!(preview["settings"], selected["settings"]);
	let (status, confirmed) = admin
		.send(
			"PUT",
			path,
			json!({"embedding":replacement,"expected_revision":revision,"confirm":true}),
		)
		.await;
	assert_eq!(status, 200, "{confirmed}");
	assert_eq!(confirmed["settings"]["active"], old);
	assert_eq!(confirmed["settings"]["pending"], replacement);
	let (status, before) = search(&app, &token, thread).await;
	assert_eq!(status, 200, "{before}");
	assert_eq!(before["model_version"], "1");
	assert_eq!(before["matches"][0]["entry_id"], entry["id"]);

	let sent = fault.requests();
	let lose_reply = matches!(
		scenario,
		SwitchScenario::LostReply | SwitchScenario::CompetingAnswers
	);
	if lose_reply {
		// The provider has received the billable input but returns no usable vector.
		fault.set(Fault::Malformed);
		let worker = tokio::spawn(semantic::worker::run_reembedding(f.store.clone()));
		let held = tokio::time::timeout(std::time::Duration::from_secs(5), async {
			loop {
				let (status, current) = admin.send("GET", path, Value::Null).await;
				assert_eq!(status, 200, "{current}");
				if current["retry"]["attempt"].is_string() {
					break current;
				}
				tokio::time::sleep(std::time::Duration::from_millis(50)).await;
			}
		})
		.await;
		worker.abort();
		let _ = worker.await;
		assert_eq!(fault.requests(), sent + 1);
		let held = held.expect("a lost paid reply requires a decision before the next sweep");
		assert_eq!(held["settings"], confirmed["settings"]);
		assert_eq!(held["retry"]["source"], "thread");
		assert!(held["retry"]["cost_micros"].is_null());
		let revision = &held["settings"]["revision"];
		let ordinary = json!({"embedding":replacement,"expected_revision":revision,"confirm":true});
		let (status, repeated) = admin.send("PUT", path, ordinary).await;
		assert_eq!(status, 200, "{repeated}");
		assert_eq!(repeated["retry"], held["retry"]);
		let approval = json!({"embedding":replacement,"expected_revision":revision,
            "retry":{"attempt":held["retry"]["attempt"],"decision":"approve"}});
		assert_eq!(viewer.send("PUT", path, approval.clone()).await.0, 403);
		let mut mixed = approval.clone();
		mixed["confirm"] = json!(true);
		assert_eq!(admin.send("PUT", path, mixed).await.0, 400);
		// The administrator who chose the switch has since lost tenant.update.
		// The source authority for the active index stays intact.
		policy["subjects"]["successor"] = json!({"kind":"user"});
		policy["subjects"]["reviewer"] = json!({"kind":"user"});
		policy["policies"].as_array_mut().unwrap().push(json!({
			"id":"former-admin","effect":"deny","subjects":{"ids":["alice"]},
			"actions":["tenant.update"],"resources":{"kinds":["tenant"]}
		}));
		let (status, changed) = common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":policy_revision,"bundle":policy}),
		)
		.await;
		assert_eq!(status, 200, "{changed}");
		assert_eq!(admin.send("PUT", path, approval.clone()).await.0, 403);
		admin = common::BrowserMapping::new(&f, "acme", "successor").await;
		let (status, still_held) = admin.send("GET", path, Value::Null).await;
		assert_eq!(status, 200, "{still_held}");
		assert_eq!(still_held["retry"], held["retry"]);
		fault.clear();
		let (status, accepted) = if scenario == SwitchScenario::CompetingAnswers {
			let reviewer = common::BrowserMapping::new(&f, "acme", "reviewer").await;
			let mut decline = approval.clone();
			decline["retry"]["decision"] = json!("decline");
			let (approved, declined) = tokio::join!(
				admin.send("PUT", path, approval.clone()),
				reviewer.send("PUT", path, decline.clone())
			);
			assert!(
				matches!((approved.0, declined.0), (200, 409) | (409, 200)),
				"{approved:?} {declined:?}"
			);
			assert_eq!(reviewer.send("PUT", path, decline).await.0, 409);
			let (status, current) = admin.send("GET", path, Value::Null).await;
			assert_eq!(status, 200, "{current}");
			assert!(current["retry"].is_null());
			assert_eq!(current["settings"]["active"], old);
			use reinhardt::query::{
				Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
			};
			let attempt: Uuid = serde_json::from_value(held["retry"]["attempt"].clone()).unwrap();
			let sql = Query::select()
				.columns(["decision", "decided_by"].map(Alias::new))
				.from(Alias::new("embedding_attempts"))
				.and_where(Expr::col("id").eq(Expr::value(attempt)))
				.to_string(PostgresQueryBuilder);
			let recorded: (String, String) = sqlx::query_as(&sql)
				.fetch_one(f.store.pool.fixture_driver())
				.await
				.unwrap();
			if declined.0 == 200 {
				assert_eq!(recorded, ("decline".into(), "reviewer".into()));
				assert_eq!(current["settings"], declined.1["settings"]);
				assert!(current["settings"]["pending"].is_null());
				assert_eq!(
					current["settings"]["revision"],
					revision.as_i64().unwrap() + 1
				);
				assert_eq!(admin.send("PUT", path, approval).await.0, 409);
				assert_eq!(fault.requests(), sent + 1);
				let (status, after) = search(&app, &token, thread).await;
				assert_eq!(status, 200, "{after}");
				assert_eq!(after["model_version"], "1");
				assert_eq!(after["matches"][0]["entry_id"], entry["id"]);
				dispose(f, &url, &schema).await;
				return;
			}
			assert_eq!(recorded, ("approve".into(), "successor".into()));
			assert_eq!(current["settings"], confirmed["settings"]);
			approved
		} else {
			admin.send("PUT", path, approval.clone()).await
		};
		assert_eq!(status, 200, "{accepted}");
		assert!(accepted["retry"].is_null());
		assert_eq!(admin.send("PUT", path, approval).await.0, 409);
		assert_eq!(fault.requests(), sent + 1);
	}
	let mut worker_store = f.store.clone();
	if scenario == SwitchScenario::Delayed {
		// A source authority and one spare for independent audit or other work.
		worker_store.pool = sqlx::postgres::PgPoolOptions::new()
			.max_connections(2)
			.connect(&url)
			.await
			.unwrap()
			.into();
		fault.set(Fault::Delayed);
	}
	let mut workers = tokio::task::JoinSet::new();
	workers.spawn(semantic::worker::run_reembedding(worker_store.clone()));
	let switched = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		if scenario == SwitchScenario::Delayed {
			fault.accepted.notified().await;
			fault.clear();
			// A competing sweep must see a durable retry time, and neither
			// the legacy job lock nor the second Work connection may be held.
			use reinhardt::query::{
				Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query,
				QueryStatementBuilder, SimpleExpr,
			};
			let mut probe = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
			let lock_free = aidash_server::database::lock_order::try_advisory_xact(
				probe.as_mut(),
				aidash_server::database::lock_order::LockResource::AdvisoryLegacyReembedding,
				aidash_server::database::lock_order::LockKey::Text("acme".into()),
				vec![SimpleExpr::FunctionCall(
					"hashtextextended".into_iden(),
					vec![
						Expr::value("acme").into(),
						Expr::value(1_019_022_i64).into(),
					],
				)],
			)
			.await
			.unwrap();
			let retry_sql = Query::select()
				.expr(Expr::col("next_attempt").gt(Expr::cust("clock_timestamp()")))
				.from(Alias::new("tenant_embedding_settings"))
				.and_where(Expr::col("tenant").eq("acme"))
				.to_string(PostgresQueryBuilder);
			let retry_scheduled: bool = aidash_server::database::native::query_scalar(&retry_sql)
				.scalar_one(&mut *probe)
				.await
				.unwrap();
			probe.rollback().await.unwrap();
			assert_eq!(
				(lock_free, retry_scheduled),
				(true, true),
				"job lock free and retry scheduled"
			);
			let spare = worker_store.pool.begin(&TEST_FIXTURE).await.unwrap();
			spare.commit().await.unwrap();
			let (status, current) = admin.send("GET", path, Value::Null).await;
			assert_eq!(status, 200, "{current}");
			assert_eq!(current["settings"], confirmed["settings"]);
			let (status, during) = search(&app, &token, thread).await;
			assert_eq!(status, 200, "{during}");
			assert_eq!(during["model_version"], "1");
			assert_eq!(during["matches"][0]["entry_id"], entry["id"]);
			fault.release.notify_one();
		}
		loop {
			let (status, current) = admin.send("GET", path, Value::Null).await;
			assert_eq!(status, 200, "{current}");
			if current["settings"]["pending"].is_null() {
				break current;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await;
	workers.shutdown().await;
	if scenario == SwitchScenario::Delayed {
		worker_store.pool.close().await;
	}
	assert_eq!(
		switched.expect("the replacement finished")["settings"]["active"],
		replacement
	);
	// The delayed case includes one search against the still-active model.
	assert_eq!(
		fault.requests(),
		sent + if scenario == SwitchScenario::Normal {
			1
		} else {
			2
		}
	);
	let (status, after) = search(&app, &token, thread).await;
	assert_eq!(status, 200, "{after}");
	assert_eq!(after["model_version"], "2");
	assert_eq!(after["matches"][0]["entry_id"], entry["id"]);

	dispose(f, &url, &schema).await;
}

#[rstest::rstest]
#[case::openai_compatible("openai_compatible")]
#[tokio::test]
async fn semantic_lifecycle_is_durable_revisioned_and_not_keyword_search(
	#[case] provider: &str,
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,

	#[future(awt)] embeddings: std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let endpoint = embeddings.url.clone();
	let server = embeddings;
	let (_, token, task) = common::bootstrap(&f, &app, &endpoint).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let mut config = spec(&endpoint);
	config.embedding.provider = provider.into();
	let first = configure(&f, &token, thread, &config, 0).await;
	assert_eq!(
		configure(&f, &token, thread, &config, 0).await["revision"],
		1
	);
	let cars = put(&app, &token, thread, "cars", "A car carries passengers.", 0).await;
	assert_eq!(
		put(&app, &token, thread, "cars", "A car carries passengers.", 0).await["id"],
		cars["id"]
	);
	put(
		&app,
		&token,
		thread,
		"bread",
		"Bread is baked in an oven.",
		0,
	)
	.await;
	assert_eq!(
		search(&app, &token, thread).await.0,
		409,
		"pending data is never a successful empty search"
	);
	semantic::worker::sweep(&f.store).await.unwrap();
	let (status, result) = search(&app, &token, thread).await;
	assert_eq!(status, 200, "{result}");
	assert_eq!(result["matches"][0]["entry_id"], cars["id"]);
	assert_eq!(result["matches"][0]["source"], json!({"kind":"memory"}));
	assert!(
		!result["matches"][0]["text"]
			.as_str()
			.unwrap()
			.contains("vehicle")
	);
	assert_eq!(result["model_version"], "1");
	// Replace the source using an optimistic revision. The old point must not
	// remain eligible even before the vector deletion has run.
	let updated = put(&app, &token, thread, "cars", "A car uses roads safely.", 1).await;
	assert_eq!(updated["revision"], 2);
	assert_eq!(search(&app, &token, thread).await.0, 409);
	semantic::worker::sweep(&f.store).await.unwrap();
	assert_eq!(
		search(&app, &token, thread).await.1["matches"][0]["revision"],
		2
	);
	config.embedding.model_version = "2".into();
	let second = configure(&f, &token, thread, &config, 1).await;
	assert_ne!(first["collection"], second["collection"]);
	assert_eq!(search(&app, &token, thread).await.0, 409);
	// Fresh pools reconstruct authority and jobs entirely from durable state.
	let restarted = f.for_workers().await.unwrap();
	semantic::worker::sweep(&restarted.store).await.unwrap();
	assert_eq!(search(&app, &token, thread).await.1["model_version"], "2");
	restarted.store.pool.close().await;
	restarted.store.control_pool.close().await;
	let current_points = request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{thread}/semantic/entries"),
		json!(null),
	)
	.await
	.1;
	let current_point = current_points["entries"]
		.as_array()
		.unwrap()
		.iter()
		.find(|e| e["id"] == cars["id"])
		.unwrap()["point_id"]
		.clone();
	let path = format!(
		"/api/threads/{thread}/semantic/entries/{}",
		cars["id"].as_str().unwrap()
	);
	assert_eq!(
		request(
			&app,
			&token,
			"DELETE",
			&path,
			json!({"expected_revision":2})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		request(
			&app,
			&token,
			"DELETE",
			&path,
			json!({"expected_revision":2})
		)
		.await
		.0,
		200
	);
	let after = search(&app, &token, thread).await;
	assert_eq!(after.0, 200, "{}", after.1);
	assert_ne!(after.1["matches"][0]["entry_id"], cars["id"]);
	semantic::worker::sweep(&f.store).await.unwrap();
	use aidash_application::ports::VectorIndex;
	assert!(
		!aidash_server::database::test_root(async |outside| {
			aidash_server::bootstrap::semantic_transport(&f.store)
				.present(
					outside,
					&config.vector,
					second["collection"].as_str().unwrap(),
					second["tenant"].as_str().unwrap(),
					&[serde_json::from_value(current_point.clone()).unwrap()],
				)
				.await
		})
		.await
		.unwrap()
	);
	// The private-network permission is not a hosted-model declaration. A
	// Tenant that forbids Keyless endpoints stops query embeddings from their next send.
	{
		use aidash_server::apps::identity::models::TenantDataProtection;
		use reinhardt::db::orm::Model;
		let policy = TenantDataProtection::build()
			.tenant("acme")
			.level("no_training")
			.forbid_plan_connections(false)
			.forbid_keyless_endpoints(true)
			.updated_at(chrono::Utc::now())
			.updated_by("fixture")
			.finish();
		f.store
			.pool
			.atomic(&TEST_FIXTURE, async |tx| {
				TenantDataProtection::objects()
					.insert_with_executor(tx, &policy)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
			.await
			.unwrap();
	}
	let refused = search(&app, &token, thread).await;
	assert_eq!(refused.0, 400, "{}", refused.1);
	assert!(
		refused.1.to_string().contains("forbids Keyless endpoints"),
		"{}",
		refused.1
	);
	drop(server);
	dispose(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn semantic_access_is_checked_before_search_and_jobs_retain_revocation(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,

	#[future(awt)] embeddings: std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let endpoint = embeddings.url.clone();
	let server = embeddings;
	let (mut policy, token, task) = common::bootstrap(&f, &app, &endpoint).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	configure(&f, &token, thread, &spec(&endpoint), 0).await;
	let cars = put(&app, &token, thread, "cars", "A car carries passengers.", 0).await;
	semantic::worker::sweep(&f.store).await.unwrap();
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"revoke-semantic","effect":"deny","subjects":{"ids":["alice"]},"actions":["semantic.read"],"resources":{"kinds":["semantic"]}}));
	let (status, response) = common::post(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{response}");
	let reindex_path = format!(
		"/api/threads/{thread}/semantic/entries/{}/reindex",
		cars["id"].as_str().unwrap()
	);
	assert_eq!(
		common::post(&app, &token, &reindex_path, json!({"expected_revision":1}))
			.await
			.0,
		403,
		"write-only permission cannot disclose a stored source in mutation responses"
	);
	// No allowed candidates means no embedding request is necessary, even when
	// the embedding backend is down. The caller cannot infer denied sources.
	drop(server);
	let response = search(&app, &token, thread).await;
	assert_eq!(response.0, 200, "{}", response.1);
	assert_eq!(response.1["matches"], json!([]));
	// Credentials are listed and revoked by the host here: the HTTP routes need
	// a Tenant Administrator Mapping in a browser (#484).
	let auth = aidash_server::authorization::Authorization {
		pool: f.store.pool.clone(),
	};
	let credential =
		aidash_server::database::test_root(async |outside| auth.credentials(outside, "acme").await)
			.await
			.unwrap()
			.into_iter()
			.find(|c| c.subject == "alice")
			.unwrap();
	aidash_server::database::test_root(async |outside| {
		auth.revoke_credential(outside, "acme", credential.id).await
	})
	.await
	.unwrap();
	{
		let query_bind_1 = Uuid::parse_str(cars["id"].as_str().unwrap()).unwrap();
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("semantic_entries"))
				.value_expr(
					reinhardt::query::Alias::new("next_attempt"),
					reinhardt::query::Expr::cust("CLOCK_TIMESTAMP()"),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	semantic::worker::sweep(&f.store).await.unwrap();
	let state: String = {
		let query_bind_1 = Uuid::parse_str(cars["id"].as_str().unwrap()).unwrap();
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("state")),
				))
				.from(reinhardt::query::Alias::new("semantic_entries"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(state, "REVOKED");
	assert_eq!(search(&app, &token, thread).await.0, 401);
	dispose(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn semantic_outage_and_input_bounds_are_visible_and_retriable(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,

	#[future(awt)] embeddings: std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let endpoint = embeddings.url.clone();
	let server = embeddings;
	let (_, token, task) = common::bootstrap(&f, &app, &endpoint).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let mut config = spec(&endpoint);
	config.embedding.dimensions = 4; // Provider's actual width is three.
	configure(&f, &token, thread, &config, 0).await;
	let cars = put(&app, &token, thread, "cars", "A car carries passengers.", 0).await;
	semantic::worker::sweep(&f.store).await.unwrap();
	let entries = request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{thread}/semantic/entries"),
		json!(null),
	)
	.await;
	assert_eq!(entries.0, 200);
	assert_eq!(entries.1["entries"][0]["state"], "ERROR");
	assert_eq!(entries.1["entries"][0]["attempts"], 1);
	assert_eq!(search(&app, &token, thread).await.0, 409);
	config.embedding.dimensions = 3;
	configure(&f, &token, thread, &config, 1).await;
	semantic::worker::sweep(&f.store).await.unwrap();
	assert_eq!(search(&app, &token, thread).await.0, 200);
	let reindex_path = format!(
		"/api/threads/{thread}/semantic/entries/{}/reindex",
		cars["id"].as_str().unwrap()
	);
	let first_reindex =
		common::post(&app, &token, &reindex_path, json!({"expected_revision":1})).await;
	let replay_reindex =
		common::post(&app, &token, &reindex_path, json!({"expected_revision":1})).await;
	assert_eq!(first_reindex.0, 200);
	assert_eq!(replay_reindex.0, 200);
	assert_eq!(first_reindex.1["point_id"], replay_reindex.1["point_id"]);
	semantic::worker::sweep(&f.store).await.unwrap();
	let (status, _) = common::post(
		&app,
		&token,
		&format!("/api/threads/{thread}/semantic/search"),
		json!({"query":"vehicle","limit":999,"max_tokens":2048}),
	)
	.await;
	assert_eq!(status, 400);
	let (status,_)=common::post(&app, &token, &format!("/api/threads/{thread}/semantic/entries"), json!({"key":"cars","expected_revision":99,"source":{"kind":"memory","text":"changed"},"metadata":{}})).await;
	assert_eq!(status, 409);
	drop(server);
	let response = search(&app, &token, thread).await;
	assert_eq!(response.0, 503, "embedding outage must fail visibly");
	assert!(response.1["matches"].is_null());
	assert!(!response.1.to_string().contains(&endpoint));
	assert!(!cars["id"].is_null());
	dispose(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn semantic_context_is_provenanced_and_revocation_hides_run_journals(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,

	#[future(awt)]
	#[from(semantic_context_is_provenanced_and_revocation_hides_run_journals_provider)]
	fixture: SemanticContextIsProvenancedAndRevocationHidesRunJournalsProvider,

	#[future(awt)] embeddings: std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	let captured = fixture.state.captured;
	let server = fixture.server;

	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let embedding_endpoint = embeddings.url.clone();
	// The embedding fixture is a Keyless endpoint on loopback (ADR 0036).
	f.store
		.keyless
		.permit_origin_of(&embedding_endpoint)
		.unwrap();
	let embedding_server = embeddings;

	let endpoint = server.url.clone();
	let (mut policy, token, task) =
		common::bootstrap_unassigned(&f, &app, &endpoint, true, false).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	configure(&f, &token, thread, &spec(&embedding_endpoint), 0).await;
	put(&app, &token, thread, "cars", "A car carries passengers.", 0).await;
	let message = f
		.store
		.message_record(&TEST_FIXTURE, thread, "alice", "Vehicle safety", None)
		.await
		.unwrap();
	let (status, indexed_message) = common::post(
		&app,
		&token,
		&format!("/api/threads/{thread}/semantic/entries"),
		json!({"key":"vehicle-safety","source":{"kind":"message","id":message.id},"expected_revision":0,"metadata":{}}),
	)
	.await;
	assert_eq!(status, 200, "{indexed_message}");
	semantic::worker::sweep(&f.store).await.unwrap();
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
	let worker = aidash_server::harness::Harness {
		federation: f.for_workers().await.unwrap(),
	};
	worker.worker_once().await.unwrap();
	worker.worker_once().await.unwrap();
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.phase().as_str(), "TOOL_CALL", "{:?}", run.causes);
	let context = captured.lock().unwrap()[0].clone();
	assert_eq!(
		context["snapshot"]["semantic_memory"]["thread"]["matches"][0]["entry_id"],
		indexed_message["id"]
	);
	assert_eq!(
		context["snapshot"]["semantic_memory"]["thread"]["model_version"],
		"1"
	);
	let count: i64 = {
		let query_bind_1 = run.id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from(reinhardt::query::Alias::new("semantic_run_reads"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(run_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(count, 1);
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-inline-semantic-memory","effect":"deny","subjects":{"ids":["alice"]},"actions":["semantic.read"],"resources":{"kinds":["semantic"]}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	let visible = request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{thread}/semantic/entries"),
		json!(null),
	)
	.await
	.1;
	assert_eq!(
		visible["entries"].as_array().unwrap().len(),
		0,
		"inline source reads require the semantic entry permission"
	);
	policy["policies"].as_array_mut().unwrap().pop();
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":2,"bundle":policy})
		)
		.await
		.0,
		200
	);
	let path = format!(
		"/api/threads/{thread}/semantic/entries/{}",
		indexed_message["id"].as_str().unwrap()
	);
	assert_eq!(
		request(
			&app,
			&token,
			"DELETE",
			&path,
			json!({"expected_revision":1})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		request(
			&app,
			&token,
			"GET",
			&format!("/api/executions/{}", run.id),
			json!(null)
		)
		.await
		.0,
		403
	);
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
	assert_eq!(captured.lock().unwrap().len(), 1);
	worker.federation.store.pool.close().await;
	worker.federation.store.control_pool.close().await;
	drop(server);
	drop(embedding_server);
	dispose(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn linked_sources_and_agent_metadata_filters_respect_original_authority(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,

	#[future(awt)] embeddings: std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	use aidash_server::domain::qualified_agent;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let endpoint = embeddings.url.clone();
	let server = embeddings;
	let (mut policy, token, task) =
		common::bootstrap_unassigned(&f, &app, &endpoint, false, false).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	configure(&f, &token, thread, &spec(&endpoint), 0).await;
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
	aidash_server::harness::Harness {
		federation: f.clone(),
	}
	.worker_once()
	.await
	.unwrap();
	let report = f
		.store
		.message_record(
			&TEST_FIXTURE,
			thread,
			&qualified_agent(
				&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
				"research",
				"1.0.0",
			),
			"A car has a steering wheel.",
			Some("semantic-report"),
		)
		.await
		.unwrap();
	f.store
		.message(
			&TEST_FIXTURE,
			thread,
			"human",
			"Vehicle safety",
			Some("semantic-vehicle-safety"),
		)
		.await
		.unwrap();
	let message = aidash_server::database::test_root(async |outside| {
		f.store.snapshot(outside, &TEST_FIXTURE, thread).await
	})
	.await
	.unwrap()
	.messages
	.iter()
	.find(|message| message.content == "Vehicle safety")
	.unwrap()
	.id;
	let mut ids = vec![];
	for (key, id, agent) in [
		("report", report.id, None),
		("message", message, Some("aidash://private/agent@1.0.0")),
	] {
		let (status,entry)=common::post(&app, &token, &format!("/api/threads/{thread}/semantic/entries"), json!({"key":key,"expected_revision":0,"source":{"kind":"message","id":id},"agent":agent,"metadata":{"topic":"transport"}})).await;
		assert_eq!(status, 200, "{entry}");
		ids.push(entry);
	}
	semantic::worker::sweep(&f.store).await.unwrap();
	let found = search(&app, &token, thread).await;
	assert_eq!(found.0, 200, "{}", found.1);
	assert_eq!(
		found.1["matches"][0]["entry_id"], ids[0]["id"],
		"agent-scoped data is not implicitly included"
	);
	let path = format!("/api/threads/{thread}/semantic/search");
	let (_,found)=common::post(&app, &token, &path, json!({"query":"vehicle","agent":"aidash://private/agent@1.0.0","metadata":{"topic":"transport"},"limit":10,"max_tokens":4096})).await;
	assert_eq!(found["matches"].as_array().unwrap().len(), 2);
	let (_, filtered) = common::post(
		&app,
		&token,
		&path,
		json!({"query":"vehicle","metadata":{"topic":"cooking"},"limit":10,"max_tokens":4096}),
	)
	.await;
	assert_eq!(filtered["matches"], json!([]));
	// An out-of-band source update invalidates a READY vector immediately. A
	// background sweep allocates a new revision and then indexes the new text.
	{
		let query_bind_1 = report.id;
		let query_bind_2 = "A car needs brakes.";
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("messages"))
				.value_expr(
					reinhardt::query::Alias::new("content"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(search(&app, &token, thread).await.0, 409);
	sqlx::query(
		&reinhardt::query::Query::update()
			.table(reinhardt::query::Alias::new("semantic_entries"))
			.value_expr(
				reinhardt::query::Alias::new("next_attempt"),
				reinhardt::query::Expr::cust("CLOCK_TIMESTAMP()"),
			)
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	semantic::worker::sweep(&f.store).await.unwrap();
	semantic::worker::sweep(&f.store).await.unwrap();
	assert!(
		search(&app, &token, thread).await.1["matches"][0]["text"]
			.as_str()
			.unwrap()
			.contains("brakes")
	);
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-original-message","effect":"deny","subjects":{"ids":["alice"]},"actions":["message.read"],"resources":{"kinds":["message"],"ids":[report.id.to_string()]}}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	assert_eq!(search(&app, &token, thread).await.1["matches"], json!([]));
	let (_, entries) = request(
		&app,
		&token,
		"GET",
		&format!("/api/threads/{thread}/semantic/entries"),
		json!(null),
	)
	.await;
	assert!(!entries.to_string().contains(&report.id.to_string()));
	// A Subject cannot configure or attach a resource across Tenants either.
	let other_tenant = common::tenant_scope(&f.store, "other").await;
	let other = f
		.store
		.create_thread(&other_tenant, "bob", "Other")
		.await
		.unwrap();
	assert_eq!(
		common::post(
			&app,
			&token,
			&format!("/api/threads/{}/semantic/index", other.id),
			configure_request(&spec(&endpoint), 0)
		)
		.await
		.0,
		403
	);
	assert_eq!(common::post(&app, &token, &format!("/api/threads/{}/semantic/entries",other.id), json!({"key":"forged","expected_revision":0,"source":{"kind":"message","id":report.id},"metadata":{}})).await.0,403);
	assert_eq!(search(&app, &token, other.id).await.0, 403);
	drop(server);
	dispose(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn semantic_postgres_restart_and_lost_points_recover(
	#[from(common::isolated_test_environment)] environment: futures_util::future::Shared<
		futures_util::future::BoxFuture<'static, Arc<common::TestEnvironment>>,
	>,
	#[future(awt)]
	#[from(isolated_application)]
	#[with(environment.clone())]
	application_fixture: common::ApplicationFixture,
	#[future(awt)] embeddings: std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	use aidash_application::ports::VectorIndex;
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let embedding = embeddings.url.clone();
	let server = embeddings;
	let (_, token, task) = common::bootstrap(&f, &app, &embedding).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let config = spec(&embedding);
	let index = configure(&f, &token, thread, &config, 0).await;
	let entry = put(
		&app,
		&token,
		thread,
		"restart",
		"A car carries passengers.",
		0,
	)
	.await;
	semantic::worker::sweep(&f.store).await.unwrap();
	assert_eq!(search(&app, &token, thread).await.0, 200);
	// Act: restart the exact PostgreSQL instance owned by the application fixture.
	environment.await.restart_database().await;
	assert_eq!(
		search(&app, &token, thread).await.1["matches"][0]["entry_id"],
		entry["id"],
		"source and acknowledged vector survive the same PostgreSQL restart"
	);
	let transport = aidash_server::bootstrap::semantic_transport(&f.store);
	transport
		.delete_point(
			&config.vector,
			index["collection"].as_str().unwrap(),
			Uuid::parse_str(entry["point_id"].as_str().unwrap()).unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(
		search(&app, &token, thread).await.0,
		503,
		"missing vectors cannot masquerade as empty retrieval"
	);
	sqlx::query(
		&reinhardt::query::Query::update()
			.table(reinhardt::query::Alias::new("semantic_entries"))
			.value_expr(
				reinhardt::query::Alias::new("next_attempt"),
				reinhardt::query::Expr::cust("CLOCK_TIMESTAMP()"),
			)
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	semantic::worker::sweep(&f.store).await.unwrap();
	assert_eq!(search(&app, &token, thread).await.0, 200);
	drop(server);
	dispose(f, &url, &schema).await;
}

use reinhardt::query::QueryStatementBuilder as _;

use reinhardt::query::SimpleExpr;

use reinhardt::query::Expr;

#[rstest::fixture]
fn embedding_fault() -> std::sync::Arc<EmbeddingFault> {
	std::sync::Arc::new(EmbeddingFault::default())
}
#[rstest::fixture]
fn embeddings_router(
	#[from(embedding_fault)] fault: std::sync::Arc<EmbeddingFault>,
) -> std::sync::Arc<Router> {
	use std::sync::atomic::Ordering;
	std::sync::Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/embeddings", http::Method::POST, reply(move |request: reinhardt::Request| {let input = request.json::<Value>().unwrap();let fault = fault.clone();async move {
            fault.requests.fetch_add(1, Ordering::AcqRel);
            match fault.mode.load(Ordering::Acquire) {
                mode if mode == Fault::Unavailable as u8 => return reinhardt::Response::new(http::StatusCode::SERVICE_UNAVAILABLE).with_json(&json!({"error":"fixture outage"})).unwrap(),
                mode if mode == Fault::Hang as u8 => tokio::time::sleep(std::time::Duration::from_secs(120)).await,
                mode if mode == Fault::Rejected as u8 => return reinhardt::Response::new(http::StatusCode::UNAUTHORIZED).with_json(&json!({"error":"fixture key rejected"})).unwrap(),
                mode if mode == Fault::Delayed as u8 => {
                    fault.accepted.notify_one();
                    fault.release.notified().await;
                }
                mode if mode == Fault::Malformed as u8 => return reinhardt::Response::ok().with_json(&json!({"unexpected":true})).unwrap(),
                _ => {}
            }
            let text=input["input"].as_str().unwrap_or_default().to_lowercase();
            // Explicit fixture semantics: related concepts share a vector even
            // when the query and stored text have no common keyword.
            let vector=if text.contains("car") || text.contains("vehicle") {vec![1.0,0.0,0.0]} else if text.contains("bread") || text.contains("baking") {vec![0.0,1.0,0.0]} else {vec![0.0,0.0,1.0]};
            reinhardt::Response::ok().with_json(&json!({"model":input["model"],"data":[{"index":0,"embedding":vector}],"usage":{"prompt_tokens":1,"total_tokens":1}})).unwrap()
        }})).into_server_router())
}
#[rstest::fixture]
async fn embeddings(
	#[from(embeddings_router)] _embeddings_router: std::sync::Arc<Router>,
	#[future(awt)]
	#[from(upstream::upstream)]
	#[with(_embeddings_router.clone())]
	server: reinhardt::test::fixtures::server::TestServerGuard,
) -> std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard> {
	std::sync::Arc::new(server)
}

#[rstest::fixture]
fn isolated_application(
	#[from(common::isolated_test_environment)] environment: futures_util::future::Shared<
		futures_util::future::BoxFuture<'static, std::sync::Arc<common::TestEnvironment>>,
	>,
	#[from(common::execution_database)]
	#[with(environment.clone())]
	database: common::DatabaseFuture,
	#[from(common::runtime)]
	#[with(database.clone())]
	runtime: common::RuntimeFuture,
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(),aidash_server::sse::Service::new(Default::default()),Arc::new(|r|r),runtime.clone())]
	application: common::ApplicationFuture,
) -> common::ApplicationFuture {
	let _ = (environment, database, runtime);
	application
}

#[derive(Clone)]
struct ControlledContextState {
	captured: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
	tool_rounds: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
#[fixture]
fn controlled_context_state() -> ControlledContextState {
	ControlledContextState {
		captured: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
		tool_rounds: Default::default(),
	}
}
#[fixture]
fn controlled_context_router(
	#[from(controlled_context_state)] state: ControlledContextState,
) -> std::sync::Arc<Router> {
	let captured = state.captured.clone();
	let received = captured.clone();
	let tool_rounds = state.tool_rounds.clone();
	std::sync::Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let body = request.json::<Value>().unwrap();
			let received = received.clone();
			let tool_rounds = tool_rounds.clone();
			async move {
				let context = common::captured_context(&body);
				let count = {
					let mut received = received.lock().unwrap();
					received.push(context);
					received.len()
				};
				let message = if count <= tool_rounds.load(std::sync::atomic::Ordering::Acquire) {
					// Each round only moves the Run to its next step. Distinct arguments keep
					// the refused calls from tripping Repeat Pause on identical refusals.
					let arguments = json!({ "round": count }).to_string();
					json!({"role":"assistant","content":null,"tool_calls":[{"id":format!("observe-{count}"),"type":"function","function":{"name":"workspace_observe","arguments":arguments}}]})
				} else {
					json!({"content":"Complete"})
				};
				let finish = if message.get("tool_calls").is_some() { "tool_calls" } else { "stop" };
				reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":finish,"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
			}
		})).into_server_router())
}
struct ControlledContextProvider {
	state: ControlledContextState,
	server: reinhardt::test::fixtures::server::TestServerGuard,
}
#[fixture]
async fn controlled_context_provider(
	#[from(controlled_context_state)] state: ControlledContextState,
	#[from(controlled_context_router)]
	#[with(state.clone())]
	_router: std::sync::Arc<Router>,
	#[future(awt)]
	#[from(upstream::upstream)]
	#[with(_router.clone())]
	server: reinhardt::test::fixtures::server::TestServerGuard,
) -> ControlledContextProvider {
	ControlledContextProvider { state, server }
}

#[derive(Clone)]
struct SemanticContextIsProvenancedAndRevocationHidesRunJournalsState {
	captured: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
}
#[fixture]
fn semantic_context_is_provenanced_and_revocation_hides_run_journals_state()
-> SemanticContextIsProvenancedAndRevocationHidesRunJournalsState {
	SemanticContextIsProvenancedAndRevocationHidesRunJournalsState {
		captured: Arc::new(Mutex::new(Vec::<Value>::new())),
	}
}
#[fixture]
fn semantic_context_is_provenanced_and_revocation_hides_run_journals_router(
	#[from(semantic_context_is_provenanced_and_revocation_hides_run_journals_state)]
	state: SemanticContextIsProvenancedAndRevocationHidesRunJournalsState,
) -> std::sync::Arc<Router> {
	let captured = state.captured.clone();
	let requests = captured.clone();
	std::sync::Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let body = request.json::<Value>().unwrap();
            let requests=requests.clone();
            async move {
                let context:Value=crate::common::captured_context(&body);
                requests.lock().unwrap().push(context);
                reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":"remember-car","type":"function","function":{"name":"workspace_observe","arguments":"{}"}}]}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
            }
        })).into_server_router())
}
struct SemanticContextIsProvenancedAndRevocationHidesRunJournalsProvider {
	state: SemanticContextIsProvenancedAndRevocationHidesRunJournalsState,
	server: reinhardt::test::fixtures::server::TestServerGuard,
}
#[fixture]
async fn semantic_context_is_provenanced_and_revocation_hides_run_journals_provider(
	#[from(semantic_context_is_provenanced_and_revocation_hides_run_journals_state)]
	state: SemanticContextIsProvenancedAndRevocationHidesRunJournalsState,
	#[from(semantic_context_is_provenanced_and_revocation_hides_run_journals_router)]
	#[with(state.clone())]
	_router: std::sync::Arc<Router>,
	#[future(awt)]
	#[from(upstream::upstream)]
	#[with(_router.clone())]
	server: reinhardt::test::fixtures::server::TestServerGuard,
) -> SemanticContextIsProvenancedAndRevocationHidesRunJournalsProvider {
	SemanticContextIsProvenancedAndRevocationHidesRunJournalsProvider { state, server }
}

/// Neither Deployment Administrator form (the shared bearer or a browser
/// context) nor another Tenant's Subject configures, reads or mutates a
/// Tenant's Semantic Index or its knowledge (#484).
#[rstest::rstest]
#[tokio::test]
async fn deployment_and_other_tenant_authority_never_reaches_semantic_index_or_knowledge(
	#[future(awt)]
	#[from(common::native_application)]
	application_fixture: common::ApplicationFixture,

	#[future(awt)] embeddings: std::sync::Arc<reinhardt::test::fixtures::server::TestServerGuard>,
) {
	// Arrange: a configured index with one stored entry, a browser administrator
	// and a Subject of a second Tenant.
	let (f, url, schema) = application_fixture.runtime.parts();
	let app = application_fixture.application.clone();
	let endpoint = embeddings.url.clone();
	let server = embeddings;
	let (_, token, task) = common::bootstrap(&f, &app, &endpoint).await;
	let thread = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;
	let config = spec(&endpoint);
	configure(&f, &token, thread, &config, 0).await;
	let entry = put(&app, &token, thread, "cars", "A car carries passengers.", 0).await;
	let browser = common::BrowserAdministrator::new(&f).await;
	common::tenant_root(&f, "other").await;
	assert_eq!(
		common::post(&app, &common::administrator_token(&f.store.pool).await, "/api/authorization/other", json!({"expected_revision":0,"bundle":{"tenant":"other","subjects":{"bob":{"kind":"user"}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]}})).await.0,
		200
	);
	let bob = common::subject_credential(&f.store, "other", "bob").await;
	let index = format!("/api/threads/{thread}/semantic/index");
	let entries = format!("/api/threads/{thread}/semantic/entries");
	let mut reconfigured = config.clone();
	reconfigured.max_results = 1;
	let reconfigure = configure_request(&reconfigured, 1);
	let overwrite = json!({"key":"cars","expected_revision":1,"source":{"kind":"memory","text":"overwritten"},"metadata":{}});
	let routes = [
		("GET", index.clone(), Value::Null),
		("POST", index.clone(), reconfigure),
		("GET", entries.clone(), Value::Null),
		("POST", entries.clone(), overwrite),
		(
			"GET",
			format!("/api/threads/{thread}/semantic/cleanup"),
			Value::Null,
		),
	];

	// Act and Assert
	for (method, path, body) in &routes {
		let (status, response) = request(
			&app,
			&common::administrator_token(&f.store.pool).await,
			method,
			path,
			body.clone(),
		)
		.await;
		assert_eq!(
			status, 403,
			"bearer administrator {method} {path}: {response}"
		);
		let (status, response) = browser.send(method, path, body.clone()).await;
		assert_eq!(
			status, 403,
			"browser administrator {method} {path}: {response}"
		);
		// A rejection of the empty probe body is plain text, so read the status only.
		let mut probe = app
			.api_http
			.request(method.parse().unwrap(), path)
			.header("Authorization", format!("Bearer {bob}"));
		if *method == "POST" {
			probe = probe.json(body);
		}
		let status = probe.send().await.unwrap().status_code();
		assert!(
			matches!(status, 400 | 403 | 404 | 422),
			"other Tenant {method} {path}: {status}"
		);
	}
	// The Tenant's own Subject still reads, and nothing changed.
	let (status, current) = common::get(&app, &token, &index).await;
	assert_eq!(status, 200, "{current}");
	assert_eq!(current["revision"], 1);
	assert_eq!(current["spec"]["max_results"], 10);
	let (status, stored) = common::get(&app, &token, &entries).await;
	assert_eq!(status, 200, "{stored}");
	assert_eq!(stored["entries"].as_array().unwrap().len(), 1);
	assert_eq!(stored["entries"][0]["id"], entry["id"]);
	drop(server);
	dispose(f, &url, &schema).await;
}
