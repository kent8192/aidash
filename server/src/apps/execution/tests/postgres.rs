#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use common::upstream_fixtures;
use http::Method;
use reinhardt::ServerRouter as Router;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use reinhardt::test::fixtures::http_client;
use reinhardt::test::fixtures::server::TestServerGuard;
use upstream_fixtures::{reply, upstream};
#[path = "support/management.rs"]
mod management;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::{
	config::Config,
	domain::*,
	federation::Federation,
	registry::{Entry, Registry, Search},
	store::Store,
};
use common::{TestEnvironment, test_environment};
use http::StatusCode;
use serde_json::json;
use sqlx::ConnectOptions;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use uuid::Uuid;

use futures_util::{
	FutureExt,
	future::{BoxFuture, Shared},
};
use rstest::fixture;

static ACME: std::sync::LazyLock<aidash_application::tenancy::TenancyScope> =
	std::sync::LazyLock::new(|| aidash_application::tenancy::TenancyScope::tenant("acme").unwrap());

type StoreFuture = Shared<BoxFuture<'static, StoreFixture>>;
#[derive(Clone)]
struct StoreFixture {
	store: Store,
	runtime: common::RuntimeFixture,
}
impl StoreFixture {
	fn parts(&self) -> (Store, String, String) {
		(
			self.store.clone(),
			self.runtime.url.clone(),
			self.runtime.schema.clone(),
		)
	}
}
#[fixture]
fn store(
	#[default("aidash://test")] node_id: &str,
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> StoreFuture {
	let node_id = aidash_domain::nodes::DeploymentId::parse(node_id).unwrap();
	async move {
		let mut runtime = runtime.await;
		runtime.federation.store.deployment = node_id.clone();
		test_root(async |outside| {
			Registry::new(runtime.federation.store.pool.clone(), &node_id)
				.unwrap()
				.seed_system(outside)
				.await
		})
		.await
		.unwrap();
		common::tenant_scope(&runtime.federation.store, "acme").await;
		StoreFixture {
			store: runtime.federation.store.clone(),
			runtime,
		}
	}
	.boxed()
	.shared()
}

async fn cleanup(store: Store, url: &str, schema: &str) {
	store.control_pool.close().await;
	store.pool.close().await;
	common::cleanup_database(url, schema).await;
}
fn entry(kind: &str, id: &str, config: serde_json::Value) -> Entry {
	serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id,"ja":"調査"},"description":{"en":"test fixture"},"capabilities":["web.search"],"languages":["en","ja"],"config":config})).unwrap()
}
async fn seed(registry: &Registry) -> Entry {
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	test_root(async |outside| registry.register(outside, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry("model","model",json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:9999/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}))).await).await.unwrap();
	crate::common::register_entry(registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry("agent","research",json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Research","bindings":[],"remove_default":[]}))).await
}
fn new_task() -> NewTask {
	NewTask {
		task_model: None,
		title: "Research".into(),
		description: "Compare Rust frameworks".into(),
		goal: None,
		requirements: json!({"capability":"web.search","language":"ja"}),
		dependencies: vec![],
		parent_id: None,
	}
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_claims_dependencies_and_idempotent_completion(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	let (store, url, schema) = _store_fixture.parts();
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	let agent = seed(&registry).await;
	let w = store
		.create_thread(&ACME, "alice", "Research")
		.await
		.unwrap();
	let task = store
		.create_task(&ACME, w.id, &new_task(), "human", Some("create"))
		.await
		.unwrap();
	assert_eq!(
		task.id,
		store
			.create_task(&ACME, w.id, &new_task(), "human", Some("create"))
			.await
			.unwrap()
			.id
	);
	let mut different = new_task();
	different.title = "Different".into();
	assert!(
		store
			.create_task(&ACME, w.id, &different, "human", Some("create"))
			.await
			.is_err()
	);
	let owner = qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
		&agent.id,
		&agent.version,
	);
	let claim = || {
		let (store, owner, agent, task) = (store.clone(), owner.clone(), agent.clone(), task.id);
		tokio::spawn(async move {
			aidash_server::database::test_root(async |outside| {
				store.claim(outside, &ACME, task, 0, &owner, &agent).await
			})
			.await
		})
	};
	let (a, b) = tokio::join!(claim(), claim());
	let (a, b) = (a.unwrap(), b.unwrap());
	assert_ne!(a.is_ok(), b.is_ok());
	let claimed = aidash_server::database::test_root(async |outside| {
		store.task(outside, &ACME, task.id).await
	})
	.await
	.unwrap();
	assert_eq!(claimed.revision, 1);
	let mut dependent = new_task();
	dependent.dependencies = vec![task.id];
	// A prerequisite and its dependent are siblings, not a parent/child cycle.
	dependent.parent_id = None;
	let child = store
		.create_task(&ACME, w.id, &dependent, "human", None)
		.await
		.unwrap();
	assert!(
		aidash_server::database::test_root(async |outside| store
			.claim(outside, &ACME, child.id, 0, &owner, &agent)
			.await)
		.await
		.is_err()
	);
	assert!(
		store
			.complete(
				&ACME,
				task.id,
				&owner,
				"complete",
				&aidash_domain::deliverable::Completion::new(
					task.id,
					"complete",
					"result".into(),
					None
				)
			)
			.await
			.is_err()
	);
	let running = store
		.transition(
			&ACME,
			task.id,
			claimed.revision,
			&owner,
			aidash_server::domain::TaskStatus::Running,
		)
		.await
		.unwrap();
	assert_eq!(running.revision, 2);
	let artifact =
		aidash_domain::deliverable::Completion::new(task.id, "complete", "result".into(), None);
	let completed = store
		.complete(&ACME, task.id, &owner, "complete", &artifact)
		.await
		.unwrap();
	let replay = store
		.complete(&ACME, task.id, &owner, "complete", &artifact)
		.await
		.unwrap();
	assert_eq!(completed.revision, replay.revision);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.snapshot(outside, &ACME, w.id)
			.await)
		.await
		.unwrap()
		.messages
		.into_iter()
		.filter(|message| message.completion.is_some())
		.collect::<Vec<_>>()
		.len(),
		1
	);
	let mut bad = artifact.clone();
	bad.text = "different".into();
	assert!(
		store
			.complete(&ACME, task.id, &owner, "complete", &bad)
			.await
			.is_ok()
	);
	assert!(
		aidash_server::database::test_root(async |outside| store
			.claim(outside, &ACME, child.id, 0, &owner, &agent)
			.await)
		.await
		.is_ok()
	);
	let w2 = store.create_thread(&ACME, "alice", "Other").await.unwrap();
	assert!(
		store
			.create_task(&ACME, w2.id, &dependent, "human", None)
			.await
			.is_err()
	);
	let events = test_root(async |outside| store.events(outside, &ACME, 0, Some(w.id), 1000).await)
		.await
		.unwrap();
	assert_eq!(
		events.iter().filter(|e| e.kind == "task.completed").count(),
		1
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn salted_run_creation_requires_a_cache_salt_key(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange a Native Agent on a Node without a Cache Salt Key.
	let (store, url, schema) = _store_fixture.parts();
	let unconfigured = store.clone().with_cache_salt(None);
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	test_root(async |outside| registry.register(outside, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry("model","model",json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:9999/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}))).await).await.unwrap();
	let agent = crate::common::register_entry(&registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry("agent","research",json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Research","bindings":[],"remove_default":[]}))).await;
	let thread = store
		.create_thread(&ACME, "alice", "Research")
		.await
		.unwrap();
	let task = store
		.create_task(&ACME, thread.id, &new_task(), "human", None)
		.await
		.unwrap();
	let owner = qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
		&agent.id,
		&agent.version,
	);
	// Act: claiming would create the Run.
	let rejected = aidash_server::database::test_root(async |outside| {
		unconfigured
			.claim(outside, &ACME, task.id, 0, &owner, &agent)
			.await
	})
	.await;
	// Assert: no Run and no claim without a key.
	assert!(
		matches!(rejected, Err(aidash_server::Error::Invalid(_))),
		"{rejected:?}"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &ACME, task.id)
			.await)
		.await
		.unwrap()
		.revision,
		0
	);
	let salted_claim = aidash_server::database::test_root(async |outside| {
		store
			.claim(outside, &ACME, task.id, 0, &owner, &agent)
			.await
	})
	.await
	.unwrap();
	assert_eq!(salted_claim.revision, 1);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn task_claim_returns_a_retired_projection_conflict_without_claiming(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

	let (federation, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token, task) =
		common::bootstrap_unassigned(&federation, &app, "http://localhost:1", false, false).await;
	let store = &federation.store;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut agent =
		crate::common::registry_entry(&federation.registry, &tenant, "research", "1.0.0").await;
	agent.config["projection_version"] = json!("legacy");
	let metadata = serde_json::to_value(agent).unwrap();
	let updated = sqlx::query(
		&Query::update()
			.table(Alias::new("registry"))
			.value(Alias::new("metadata"), metadata)
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("id").eq("research"))
			.and_where(Expr::col("version").eq("1.0.0"))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(updated.rows_affected(), 1);

	let (status, result) = common::post(
		&app,
		&token,
		&format!("/api/tasks/{task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 409, "{result}");
	assert_eq!(result["code"], "projection_retired");
	assert!(
		result["error"]
			.as_str()
			.unwrap()
			.contains("PROJECTION_RETIRED")
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store.task(outside, &ACME, task).await)
			.await
			.unwrap()
			.status,
		TaskStatus::Open
	);
	assert!(
		aidash_server::database::test_root(async |outside| store.runs(outside, &ACME).await)
			.await
			.unwrap()
			.is_empty()
	);
	drop(app);
	common::cleanup(federation, &url, &schema).await;
}

#[rstest::rstest]
#[case::old_projection("projection_version", "legacy")]
#[case::ordered_projection("projection_version", "ordered")]
#[case::old_contract("harness_contract", "legacy@1")]
#[tokio::test]
async fn a_run_with_a_retired_pin_fails_at_the_next_worker_step(
	#[from(store)] _fixture: StoreFuture,
	#[from(authenticated_runtime)]
	#[with(_fixture.clone())]
	runtime: common::RuntimeFuture,
	#[case] field: &str,
	#[case] retired: &str,
) {
	let runtime = runtime.await;
	let (federation, url, schema) = runtime.parts();
	let store = federation.store.clone();
	let agent = seed(&federation.registry).await;
	let thread = store
		.create_thread(&ACME, "alice", "Retired rendering")
		.await
		.unwrap();
	let task = store
		.create_task(&ACME, thread.id, &new_task(), "human", None)
		.await
		.unwrap();
	let run = common::admitted_run(&federation, "acme", &task, &agent).await;
	// Model an existing row created before this release. The retired pin is
	// part of the immutable definition and its snapshot digest.
	let token = Uuid::new_v4();
	let mut leased = store.lease_run(token, 30).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	let snapshot = leased.context.binding_snapshot.as_mut().unwrap();
	let root = snapshot
		.definitions
		.iter_mut()
		.find(|item| item.identity == snapshot.agent)
		.unwrap();
	if field == "projection_version" {
		root.definition.config["harness_contract"] = json!("legacy@1");
	}
	root.definition.config[field] = json!(retired);
	let metadata = serde_json::to_value(&root.definition).unwrap();
	root.digest = aidash_domain::registry::rules::digest(&metadata);
	// The authority recheck compares the pinned digest with the Registry row.
	// Seed both records as they would have been written before retirement.
	use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
	let updated = sqlx::query(
		&Query::update()
			.table(Alias::new("registry"))
			.value(Alias::new("metadata"), metadata)
			.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
			.and_where(Expr::col(Alias::new("id")).eq(root.identity.id.clone()))
			.and_where(Expr::col(Alias::new("version")).eq(root.identity.version.clone()))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(updated.rows_affected(), 1);
	snapshot.validate().unwrap();
	// Persist provider history and its journal while the historical pin is in
	// effect, as an upgraded worker would find it after a restart.
	let previous = aidash_domain::context::ContextEvent::Assistant {
		epoch: 1,
		text: "Earlier provider turn".into(),
		calls: vec![],
		provider_activity: vec![],
		reasoning: None,
	};
	leased.context.push(previous.clone());
	store
		.save_run(
			&ACME,
			&leased,
			token,
			aidash_domain::run_state::RunEventKind::Thinking,
		)
		.await
		.unwrap();
	let before =
		aidash_server::database::test_root(async |outside| store.run(outside, &ACME, run.id).await)
			.await
			.unwrap();
	assert_eq!(before.context.journal.head, 1);
	let saved_history: serde_json::Value = sqlx::query_scalar(
		&Query::select()
			.column("event")
			.from("run_context_events")
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("seq").eq(1))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(saved_history, serde_json::to_value(previous).unwrap());
	let app = common::application(federation.clone()).await;
	let actor = common::tenant_token(&store, "acme").await;
	let (status, refused) = common::post(
		&app,
		&actor,
		&format!("/api/executions/{}/message", run.id),
		json!({"content":"","idempotency_key":Uuid::new_v4(),"attachment_ids":[Uuid::new_v4()]}),
	)
	.await;
	assert_eq!(status, 409, "{refused}");
	assert_eq!(refused["code"], "projection_retired");
	drop(app);
	let harness = aidash_server::harness::Harness { federation };
	assert!(harness.worker_once().await.unwrap());
	let failed =
		aidash_server::database::test_root(async |outside| store.run(outside, &ACME, run.id).await)
			.await
			.unwrap();
	let error = failed.causes.end_detail().unwrap_or_default();
	assert!(
		error.starts_with("PROJECTION_RETIRED:") && error.contains(retired),
		"{failed:?}"
	);
	assert!(failed.recovery.retry.is_none());
	let usage: Option<Uuid> = sqlx::query_scalar(
		&Query::select()
			.column("attempt_id")
			.from("inference_usage")
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(usage, None);

	for _ in 0..3 {
		if aidash_server::database::test_root(async |outside| {
			store.run(outside, &ACME, run.id).await
		})
		.await
		.unwrap()
		.phase() == RunPhase::Failed
		{
			break;
		}
		assert!(harness.worker_once().await.unwrap());
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| store.run(outside, &ACME, run.id).await)
			.await
			.unwrap()
			.phase(),
		RunPhase::Failed
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &ACME, task.id)
			.await)
		.await
		.unwrap()
		.status,
		TaskStatus::Failed
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn lease_fencing_and_uncertain_effect_reconciliation(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	let (store, url, schema) = _store_fixture.parts();
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	let agent = seed(&registry).await;
	let w = store
		.create_thread(&ACME, "alice", "Journal")
		.await
		.unwrap();
	let task = store
		.create_task(&ACME, w.id, &new_task(), "human", None)
		.await
		.unwrap();
	let run = common::local_run(&store, &ACME, &task, &agent).await;
	let token = Uuid::new_v4();
	let mut leased = store.lease_run(token, 30).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	leased.state = aidash_domain::run_state::RunState::Thinking(Default::default());
	leased.context.source_observation = Some(
		aidash_domain::context::sources::SourceObservation::new(
			"0:0:0".into(),
			"sha256:fixture".into(),
			json!({"memory":{"fact":"observed before inference"}}),
		)
		.unwrap(),
	);
	let revision = leased.revision;
	aidash_application::ports::execution::ExecutionStore::observe_sources(
		&store.for_run(ACME.clone()),
		&mut leased,
		token,
	)
	.await
	.unwrap();
	assert_eq!(leased.revision, revision + 1);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store.run(outside, &ACME, run.id).await)
			.await
			.unwrap()
			.context
			.source_observation
			.as_ref()
			.unwrap()
			.content,
		leased.context.source_observation.as_ref().unwrap().content
	);
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
	let first = store
		.invocation_start(
			&ACME,
			&leased,
			token,
			"effect",
			"unsafe",
			&json!({"action":"write"}),
			false,
		)
		.await
		.unwrap();
	assert_eq!(first.status, "STARTED");
	store
		.invocation_start(
			&ACME,
			&leased,
			token,
			"not-delivered",
			"unsafe",
			&json!({}),
			false,
		)
		.await
		.unwrap();
	assert_eq!(
		store
			.invocation_not_delivered(&ACME, &leased, token, "not-delivered",)
			.await
			.unwrap(),
		1
	);
	store
		.invocation_start(
			&ACME,
			&leased,
			token,
			"answer-lost",
			"unsafe",
			&json!({}),
			false,
		)
		.await
		.unwrap();
	store
		.invocation_answer_lost(&ACME, &leased, token, "answer-lost")
		.await
		.unwrap();
	store
		.invocation_start(
			&ACME,
			&leased,
			token,
			"exhausted",
			"unsafe",
			&json!({}),
			false,
		)
		.await
		.unwrap();
	for attempt in 1..=6 {
		assert_eq!(
			store
				.invocation_not_delivered(&ACME, &leased, token, "exhausted")
				.await
				.unwrap(),
			attempt
		);
		if attempt < 6 {
			let resumed = store
				.invocation_start(
					&ACME,
					&leased,
					token,
					"exhausted",
					"unsafe",
					&json!({}),
					false,
				)
				.await
				.unwrap();
			assert_eq!(resumed.status, "STARTED");
		}
	}
	{
		let query_bind_1 = run.id;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("run_leases"))
				.value_expr(
					reinhardt::query::Alias::new("until"),
					reinhardt::query::Expr::cust("CURRENT_TIMESTAMP - INTERVAL '1 SECOND'"),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(run_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let new_token = Uuid::new_v4();
	let recovered = store.lease_run(new_token, 30).await.unwrap().unwrap();
	assert!(recovered.recovery.lease_recoveries > 0);
	let exhausted = store
		.invocation_start(
			&ACME,
			&recovered,
			new_token,
			"exhausted",
			"unsafe",
			&json!({}),
			false,
		)
		.await
		.unwrap();
	assert_eq!(exhausted.status, "STARTED");
	assert!(exhausted.result.is_none());
	let retry = store
		.invocation_start(
			&ACME,
			&recovered,
			new_token,
			"not-delivered",
			"unsafe",
			&json!({}),
			false,
		)
		.await
		.unwrap();
	assert_eq!(retry.status, "STARTED");
	assert!(retry.delivery_pending);
	assert_eq!(retry.delivery_failures, 1);
	let stopped_again = store
		.invocation_start(
			&ACME,
			&recovered,
			new_token,
			"not-delivered",
			"unsafe",
			&json!({}),
			false,
		)
		.await
		.unwrap();
	assert_eq!(stopped_again.status, "UNCERTAIN");
	assert_eq!(stopped_again.uncertain_reason, None);
	let lost = store
		.invocation_start(
			&ACME,
			&recovered,
			new_token,
			"answer-lost",
			"unsafe",
			&json!({}),
			false,
		)
		.await
		.unwrap();
	assert_eq!(lost.status, "UNCERTAIN");
	assert_eq!(lost.uncertain_reason.as_deref(), Some("answer_lost"));
	assert_eq!(
		recovered
			.context
			.source_observation
			.as_ref()
			.unwrap()
			.content,
		leased.context.source_observation.as_ref().unwrap().content
	);
	assert!(
		aidash_application::ports::execution::ExecutionStore::observe_sources(
			&store.for_run(ACME.clone()),
			&mut leased,
			token
		)
		.await
		.is_err()
	);
	assert!(
		store
			.invocation_finish(&ACME, &leased, token, "effect", &json!("stale"))
			.await
			.is_err()
	);
	let uncertain = store
		.invocation_start(
			&ACME,
			&recovered,
			new_token,
			"effect",
			"unsafe",
			&json!({"action":"write"}),
			false,
		)
		.await
		.unwrap();
	assert_eq!(uncertain.status, "UNCERTAIN");
	let request = store
		.human_request(
			&ACME,
			&recovered,
			"CONFIRMATION",
			"Verify the external result",
			"effect:reconcile",
		)
		.await
		.unwrap();
	store
		.answer(&ACME, request.id, json!({"result":"verified"}))
		.await
		.unwrap();
	store
		.invocation_finish(&ACME, &recovered, new_token, "effect", &json!("verified"))
		.await
		.unwrap();
	let replay = store
		.invocation_start(
			&ACME,
			&recovered,
			new_token,
			"effect",
			"unsafe",
			&json!({"action":"write"}),
			false,
		)
		.await
		.unwrap();
	assert_eq!(replay.status.as_str(), "COMPLETED");
	assert_eq!(replay.result, Some(json!("verified")));
	assert!(
		store
			.invocation_start(
				&ACME,
				&recovered,
				new_token,
				"effect",
				"unsafe",
				&json!({"action":"other"}),
				false
			)
			.await
			.is_err()
	);
	cleanup(store, &url, &schema).await;
}

async fn invocation_status(store: &Store, key: &str) -> (String, Option<serde_json::Value>) {
	let status = sqlx::query_scalar::<_, String>(
		&Query::select()
			.column(Alias::new("status"))
			.from(Alias::new("invocations"))
			.and_where(Expr::col(Alias::new("idempotency_key")).eq(Expr::value(key)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	let result = sqlx::query_scalar::<_, Option<serde_json::Value>>(
		&Query::select()
			.column(Alias::new("result"))
			.from(Alias::new("invocations"))
			.and_where(Expr::col(Alias::new("idempotency_key")).eq(Expr::value(key)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	(status, result)
}

#[rstest::rstest]
#[tokio::test]
async fn a_refused_invocation_is_accepted_and_resume_starts_it_again(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	// Arrange
	let (store, url, schema) = _store_fixture.parts();
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	let agent = seed(&registry).await;
	let w = store
		.create_thread(&ACME, "alice", "Refusals")
		.await
		.unwrap();
	let task = store
		.create_task(&ACME, w.id, &new_task(), "human", None)
		.await
		.unwrap();
	common::local_run(&store, &ACME, &task, &agent).await;
	let token = Uuid::new_v4();
	let mut leased = store.lease_run(token, 30).await.unwrap().unwrap();
	leased.state = aidash_domain::run_state::RunState::Thinking(Default::default());
	let refusal = aidash_domain::tool::AuthorityRefusal {
		tool: "task_delegate".into(),
		check: aidash_domain::tool::RefusalCheck::Policy,
		action: Some("task.delegate".into()),
		subject: None,
		call: None,
	};
	for (key, replay_safe) in [("replay-safe", true), ("unsafe", false)] {
		store
			.invocation_start(&ACME, &leased, token, key, "tool", &json!({}), replay_safe)
			.await
			.unwrap();
		// Act: the call is refused, which the CHECK constraint must accept.
		store
			.invocation_refused(&ACME, &leased, token, key, &refusal)
			.await
			.unwrap();
		let (status, result) = invocation_status(&store, key).await;
		// Assert
		assert_eq!(status, "REFUSED");
		let error = result.unwrap()["error"].take();
		assert_eq!(error["code"], "authority_refused", "{error}");
		assert_eq!(
			error["quotes"][0]["text"], "task_delegate: task.delegate was denied",
			"{error}"
		);
		// Act: resuming starts the same key again.
		let resumed = store
			.invocation_start(&ACME, &leased, token, key, "tool", &json!({}), replay_safe)
			.await
			.unwrap();
		// Assert: reopened, never made uncertain for a person to reconcile.
		assert_eq!(resumed.status, "STARTED", "{key}");
		assert_eq!(
			invocation_status(&store, key).await,
			("STARTED".into(), None)
		);
	}
	// A finished call is never refused afterwards.
	store
		.invocation_start(&ACME, &leased, token, "done", "tool", &json!({}), true)
		.await
		.unwrap();
	store
		.invocation_finish(&ACME, &leased, token, "done", &json!({"ok":true}))
		.await
		.unwrap();
	store
		.invocation_refused(&ACME, &leased, token, "done", &refusal)
		.await
		.unwrap();
	assert_eq!(
		invocation_status(&store, "done").await,
		("COMPLETED".into(), Some(json!({"ok":true})))
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn registry_versions_and_authenticated_api(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(authenticated_runtime)]
	#[with(_store_fixture.clone())]
	_api_runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::default(), aidash_server::sse::Service::new(aidash_server::sse::Settings::default()), Arc::new(|router| router), _api_runtime.clone())]
	_application: common::ApplicationFixture,
	http_client: reqwest::Client,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	seed(&registry).await;
	let skill = entry(
		"skill",
		"research-guide",
		json!({"instructions":"Keep citations"}),
	);
	crate::common::register_entry(
		&registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		skill.clone(),
	)
	.await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| registry
			.get(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&skill.id,
				&skill.version
			)
			.await)
		.await
		.unwrap(),
		skill
	);
	let mut changed = skill;
	changed.description.insert("en".into(), "Changed".into());
	assert!(
		test_root(async |outside| registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				changed
			)
			.await)
		.await
		.is_err()
	);
	let matches = aidash_server::database::test_root(async |outside| {
		registry
			.list(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
				&Search {
					kind: Some("agent".into()),
					capability: Some("web.search".into()),
					language: Some("ja".into()),
					..Default::default()
				},
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(matches.len(), 1);
	let f = _api_runtime.await.federation;
	let token = common::tenant_token(&f.store, "acme").await;

	let router = _application.application.clone();
	let unauth = http_client
		.request(Method::GET, router.url("/api/state"))
		.send()
		.await
		.unwrap();
	assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
	let auth = http_client
		.request(Method::GET, router.url("/api/state"))
		.bearer_auth(token)
		.send()
		.await
		.unwrap();
	assert_eq!(auth.status(), StatusCode::OK);
	let peer = http_client
		.request(Method::POST, router.url("/federation/v0.1/scoped/discover"))
		.header("x-aidash-protocol", aidash_server::config::PROTOCOL_VERSION)
		.header("content-type", "application/json")
		.body("{}")
		.send()
		.await
		.unwrap();
	assert_eq!(peer.status(), StatusCode::UNAUTHORIZED);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn human_requests_controls_and_cancellation_keep_decisions_durable(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(authenticated_runtime)]
	#[with(_store_fixture.clone())]
	_api_runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::default(), aidash_server::sse::Service::new(aidash_server::sse::Settings::default()), Arc::new(|router| router), _api_runtime.clone())]
	_application: common::ApplicationFixture,
	http_client: reqwest::Client,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	let agent = seed(&registry).await;
	let thread = store
		.create_thread(&ACME, "alice", "Controls")
		.await
		.unwrap();
	let task = store
		.create_task(&ACME, thread.id, &new_task(), "human", None)
		.await
		.unwrap();
	let federation = _api_runtime.await.federation;
	let run = common::admitted_run(&federation, "acme", &task, &agent).await;
	let token = common::tenant_token(&store, "acme").await;
	let harness = aidash_server::harness::Harness {
		federation: federation.clone(),
	};
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("control"), "PAUSED")
				.value_expr(
					Alias::new("control_source"),
					Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN 'system' ELSE control_source END"),
				)
				.value_expr(
					Alias::new("control_revision"),
					Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
				)
				.value(
					Alias::new("causes"),
					json!({"current_wait":{"kind":"identity_status","detail":"identity status unavailable"}}),
				)
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let explicitly_paused = store
		.control(
			&ACME,
			run.id,
			aidash_server::domain::RunControlAction::Pause,
		)
		.await
		.unwrap();
	assert_eq!(explicitly_paused.control.as_str(), "PAUSED");
	assert_eq!(explicitly_paused.causes.current_wait, None);
	assert!(!harness.worker_once().await.unwrap());
	assert_eq!(
		store
			.control(
				&ACME,
				run.id,
				aidash_server::domain::RunControlAction::Resume
			)
			.await
			.unwrap()
			.control
			.as_str(),
		"ACTIVE"
	);
	for kind in [
		"QUESTION",
		"APPROVAL_REQUIRED",
		"CONFIRMATION",
		"INFORMATION_REQUEST",
	] {
		let request = store
			.human_request(&ACME, &run, kind, "Proceed?", kind)
			.await
			.unwrap();
		assert_eq!(
			store
				.human_request(&ACME, &run, kind, "Proceed?", kind)
				.await
				.unwrap()
				.id,
			request.id
		);
		assert!(
			store
				.human_request(&ACME, &run, kind, "Changed?", kind)
				.await
				.is_err()
		);
		assert!(store.answer(&ACME, request.id, json!(null)).await.is_err());
		assert_eq!(
			store
				.answer(&ACME, request.id, json!(false))
				.await
				.unwrap()
				.response,
			Some(json!(false))
		);
		assert_eq!(
			store
				.answer(&ACME, request.id, json!(false))
				.await
				.unwrap()
				.id,
			request.id
		);
		assert!(store.answer(&ACME, request.id, json!(true)).await.is_err());
	}
	let router = _application.application.clone();
	let response = http_client
		.request(
			Method::POST,
			router.url(format!("/api/executions/{}/message", run.id)),
		)
		.header("Authorization", format!("Bearer {token}"))
		.header("content-type", "application/json")
		.body(r#"{"content":"Keep the source citations."}"#)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), StatusCode::OK);
	let snapshot = aidash_server::database::test_root(async |outside| {
		store.snapshot(outside, &ACME, thread.id).await
	})
	.await
	.unwrap();
	assert_eq!(snapshot.messages[0].sender, "alice");
	store
		.control(
			&ACME,
			run.id,
			aidash_server::domain::RunControlAction::Cancel,
		)
		.await
		.unwrap();
	assert!(harness.worker_once().await.unwrap());
	assert_eq!(
		aidash_server::database::test_root(async |outside| store.run(outside, &ACME, run.id).await)
			.await
			.unwrap()
			.phase()
			.as_str(),
		"CANCELLED"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &ACME, task.id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"CANCELLED"
	);
	assert!(
		store
			.control(
				&ACME,
				run.id,
				aidash_server::domain::RunControlAction::Resume
			)
			.await
			.is_err()
	);
	cleanup(store, &url, &schema).await;
}

#[fixture]
fn peer_client() -> reqwest::Client {
	// Outage/retry tests intentionally bound a failed peer request to two seconds.
	reqwest::Client::builder()
		.timeout(std::time::Duration::from_secs(2))
		.build()
		.unwrap()
}
#[fixture]
fn federation(
	#[from(store)] store_fixture: StoreFuture,
	peer_client: reqwest::Client,
) -> common::RuntimeFuture {
	async move {
		let store_fixture = store_fixture.await;
		let store = &store_fixture.store;
		let federation = Federation {
			sandbox: Default::default(),
			store: store.clone(),
			registry: Registry::new(store.pool.clone(), &store.deployment)
				.unwrap()
				.with_keyless_origins(store.keyless.clone()),
			config: Config {
				smtp: None,
				scratch_policy: Default::default(),
				egress_prices: Default::default(),
				credential_max_seconds: 90 * 24 * 60 * 60,
				deployment: store.deployment.clone(),
				endpoint: "http://127.0.0.1:18080".into(),
				database_url: store.pool.connect_options().to_url_lossy().to_string(),
				database_auth_mode: aidash_domain::workload::DatabaseAuthMode::Local,
				expected_database_role: None,
				nats_url: "nats://127.0.0.1:1".into(),

				web_dir: "web/dist".into(),
				lease_seconds: 30,
				tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
					aidash_domain::offering::Offering::SelfHosted,
				),
				demo_data: false,
				oidc: None,
				sign_in: None,
				marketplace: aidash_server::config::marketplace::MarketplaceSettings {
					endpoint: None,
					connections: Vec::new(),
					poll_seconds: 60,
				},
				common_auth: None,
				common_issuers: None,
				federation: true,
				deployment_key: None,
				tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
				preview: None,
				dashboard_origin: "http://localhost:3000".into(),
				transaction_seed_key: [7; 32],
				upload_expiry_seconds: 86_400,
			},
			client: peer_client,
			notify: Arc::new(tokio::sync::Notify::new()),
		}
		.bind_in_process();
		let mut runtime = store_fixture.runtime;
		runtime.federation = federation;
		runtime
	}
	.boxed()
	.shared()
}

async fn running_task(f: &Federation, agent: &Entry, thread: Uuid, parent: Option<Uuid>) -> Task {
	let store = &f.store;
	let mut input = new_task();
	input.parent_id = parent;
	let task = store
		.create_task(&ACME, thread, &input, "alice", None)
		.await
		.unwrap();
	let owner = qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
		&agent.id,
		&agent.version,
	);
	if parent.is_some() {
		aidash_server::database::test_root(async |outside| {
			store
				.claim(outside, &ACME, task.id, task.revision, &owner, agent)
				.await
		})
		.await
		.unwrap();
	} else {
		common::admitted_run(f, "acme", &task, agent).await;
	}
	let task = aidash_server::database::test_root(async |outside| {
		store.task(outside, &ACME, task.id).await
	})
	.await
	.unwrap();
	store
		.transition(
			&ACME,
			task.id,
			task.revision,
			&owner,
			aidash_server::domain::TaskStatus::Running,
		)
		.await
		.unwrap()
}
async fn final_response(store: &Store, task: Uuid) {
	let response = aidash_server::provider::ModelResponse {
		text: "Report using the available results".into(),
		..Default::default()
	};
	{
		let query_bind_1 = task;
		let query_bind_2 = common::tool_pending(json!({"response":response,"cursor":0}));
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("phase"),
					reinhardt::query::Expr::cust("'TOOL_CALL'"),
				)
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(store.pool.fixture_driver())
		.await
	}
	.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn parent_can_finish_after_explicit_child_abandonment(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::default(), aidash_server::sse::Service::new(aidash_server::sse::Settings::default()), Arc::new(|router| router), _federation.clone())]
	_application: common::ApplicationFixture,
	http_client: reqwest::Client,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let token = common::tenant_token(&store, "acme").await;
	let agent = seed(&f.registry).await;
	let thread = store
		.create_thread(&ACME, "alice", "Partial results")
		.await
		.unwrap();
	let parent = running_task(&f, &agent, thread.id, None).await;
	let mut children = Vec::new();
	for status in [
		TaskStatus::Failed,
		TaskStatus::Blocked,
		TaskStatus::Cancelled,
	] {
		let child = running_task(&f, &agent, thread.id, Some(parent.id)).await;
		let child = store
			.transition(
				&ACME,
				child.id,
				child.revision,
				child.owner.as_deref().unwrap(),
				status,
			)
			.await
			.unwrap();
		{
			let query_bind_1 = child.id;
			sqlx::query(
				&reinhardt::query::Query::update()
					.table(reinhardt::query::Alias::new("task_executions"))
					.value_expr(
						reinhardt::query::Alias::new("control"),
						reinhardt::query::Expr::cust("'PAUSED'"),
					)
					.value_expr(
						reinhardt::query::Alias::new("control_source"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN 'system' ELSE control_source END"),
					)
					.value_expr(
						reinhardt::query::Alias::new("control_revision"),
						reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(task_id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.execute(store.pool.fixture_driver())
			.await
		}
		.unwrap();
		children.push(child);
	}
	final_response(&store, parent.id).await;
	let harness = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	harness.worker_once().await.unwrap();
	let run: Run = {
		let query_bind_1 = parent.id;
		aidash_server::database::query_as(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk),
				))
				.from(reinhardt::query::Alias::new("task_executions"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(store.pool.in_scope(&ACME))
		.await
	}
	.unwrap();
	assert_eq!(run.phase().as_str(), "WAITING");
	let request_id = request_id(&run);
	for child in children {
		assert!(
			store
				.abandon_task(&ACME, child.id, child.revision + 1, "No longer needed")
				.await
				.is_err()
		);
		assert!(
			store
				.abandon_task(&ACME, child.id, child.revision, " ")
				.await
				.is_err()
		);
		let app = _application.application.clone();
		let response = http_client
			.request(
				Method::POST,
				app.url(format!("/api/tasks/{}/abandon", child.id)),
			)
			.header("authorization", format!("Bearer {token}"))
			.header("content-type", "application/json")
			.body(
				json!({"revision":child.revision,"reason":"Tenant subject accepts partial results"})
					.to_string(),
			)
			.send()
			.await
			.unwrap();
		assert_eq!(response.status(), StatusCode::OK);
		assert_eq!(
			aidash_server::database::test_root(async |outside| store
				.task(outside, &ACME, child.id)
				.await)
			.await
			.unwrap()
			.status
			.as_str(),
			"ABANDONED"
		);
	}
	store
		.answer(
			&ACME,
			request_id,
			json!("Continue with the remaining results"),
		)
		.await
		.unwrap();
	harness.worker_once().await.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store.run(outside, &ACME, run.id).await)
			.await
			.unwrap()
			.phase()
			.as_str(),
		"THINKING"
	);
	final_response(&store, parent.id).await;
	harness.worker_once().await.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &ACME, parent.id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"COMPLETED"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.snapshot(outside, &ACME, thread.id)
			.await)
		.await
		.unwrap()
		.messages
		.into_iter()
		.filter(|message| message.completion.is_some())
		.collect::<Vec<_>>()
		.len(),
		1
	);
	let events =
		test_root(async |outside| store.events(outside, &ACME, 0, Some(thread.id), 1000).await)
			.await
			.unwrap();
	assert_eq!(
		events
			.iter()
			.filter(|e| e.kind == "task.abandoned"
				&& e.data["reason"] == "Tenant subject accepts partial results")
			.count(),
		3
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn successful_tool_retry_resets_the_next_invocation_budget(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
	#[from(successful_tool_retry_resets_the_next_invocation_budget_router)] _router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();

	let endpoint = server.url.clone();
	let f = _federation.await.federation;
	// The tool fixture is a loopback endpoint the Deployment permits (#376).
	f.store.keyless.permit_origin_of(&endpoint).unwrap();
	seed(&f.registry).await;
	crate::common::register_entry(&f.registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry(
			"tool",
			"retry-tool",
			json!({"registry_deployment":f.config.deployment,"provider":"integration.http@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":endpoint,"replay":"idempotent"}}),
		)).await;
	let agent = crate::common::register_entry(&f.registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry("agent", "retry-agent", json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Test retries","bindings":[{"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"retry-tool","version":"1.0.0"},"alias":"plugin_0","exposure":"eager","narrow":{}}],"remove_default":[]}))).await;
	let thread = store
		.create_thread(&ACME, "alice", "Retries")
		.await
		.unwrap();
	let task = running_task(&f, &agent, thread.id, None).await;
	let response = aidash_server::provider::ModelResponse {
		tool_calls: (1..=2)
			.map(|call| aidash_server::provider::ToolCall {
				id: call.to_string(),
				name: "plugin_0".into(),
				arguments: json!({"call":call}),
			})
			.collect(),
		..Default::default()
	};
	{
		let query_bind_1 = task.id;
		let query_bind_2 = {
			let mut pending = common::tool_pending(json!({"response":response,"cursor":0}));
			pending["recovery"]["retry"] = json!(RetryState {
				count: 5,
				at: chrono::Utc::now() - chrono::Duration::seconds(1),
				waits: 0,
			});
			pending
		};
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("phase"),
					reinhardt::query::Expr::cust("'TOOL_CALL'"),
				)
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.value(Alias::new("causes"), json!({"current_wait":{"kind":"tool_endpoint","detail":"prior transient error"},"last_transient_error":"tool_endpoint"}))
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let harness = aidash_server::harness::Harness { federation: f };
	harness.worker_once().await.unwrap();
	let run: Run = {
		let query_bind_1 = task.id;
		aidash_server::database::query_as(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk),
				))
				.from(reinhardt::query::Alias::new("task_executions"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(store.pool.in_scope(&ACME))
		.await
	}
	.unwrap();
	assert_eq!(json!(run.state)["data"]["cursor"], 1);
	assert!(run.recovery.retry.is_none());
	assert!(run.causes.current_wait.is_none());
	harness.worker_once().await.unwrap();
	let run =
		aidash_server::database::test_root(async |outside| store.run(outside, &ACME, run.id).await)
			.await
			.unwrap();
	assert_eq!(run.phase().as_str(), "TOOL_CALL");
	assert_eq!(run.recovery.retry.as_ref().unwrap().count, 1);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &ACME, task.id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"RUNNING"
	);
	drop(server);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn integration_failures_reach_the_agent_without_replay_or_schema_escape(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
	#[from(upstream_fixtures::hits)] source_hits: Arc<std::sync::atomic::AtomicUsize>,
	#[from(rejected_sources_router)]
	#[with(source_hits.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	use aidash_server::harness::Harness;

	let (store, database_url, schema) = _store_fixture.clone().await.parts();

	let endpoint = server.url.clone();
	let federation = _federation.await.federation;
	// The model fixture is a Keyless endpoint on loopback (ADR 0036).
	federation
		.store
		.keyless
		.permit_origin_of(&endpoint)
		.unwrap();
	crate::common::register_entry(&federation.registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry("model", "web-model", json!({"provider":"openai_compatible","model_id":"fixture","endpoint":format!("{endpoint}/v1"),"context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}))).await;
	test_root(async |outside| federation
		.registry
		.register(outside, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), { let mut tool = entry(
			"tool",
			"web-fetch",
			json!({"registry_deployment":federation.config.deployment,"provider":"integration.http@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":format!("{endpoint}/evidence"),"replay":"read_only"}}),
		); tool.schema = json!({"type":"object","properties":{"url":{"type":"string","pattern":"^http://127\\.0\\.0\\.1:"}},"required":["url"],"additionalProperties":false}); tool })
		.await).await
		.unwrap();
	let agent = crate::common::register_entry(&federation.registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry("agent", "web-research", json!({"model":{"id":"web-model","version":"1.0.0"},"instructions":"Use available public evidence","bindings":[{"kind":"tool","target":{"registry_deployment":federation.config.deployment,"id":"web-fetch","version":"1.0.0"},"alias":"plugin_0","exposure":"eager","narrow":{}}],"remove_default":[]}))).await;
	let thread = store
		.create_thread(&ACME, "alice", "Web research")
		.await
		.unwrap();
	let task = running_task(&federation, &agent, thread.id, None).await;
	let harness = Harness { federation };
	for _ in 0..40 {
		let progress = harness.worker_once().await.unwrap();
		if !progress {
			break;
		}
		if aidash_server::database::test_root(async |outside| {
			store.task(outside, &ACME, task.id).await
		})
		.await
		.unwrap()
		.status == aidash_server::domain::TaskStatus::Completed
		{
			break;
		}
	}
	let run = aidash_server::database::test_root(async |outside| store.runs(outside, &ACME).await)
		.await
		.unwrap()
		.remove(0);
	assert_eq!(
		run.phase().as_str(),
		"COMPLETED",
		"error={:?}, pending={}, history={}",
		run.causes,
		json!(run.state)["data"],
		json!(run.context.history)
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &ACME, task.id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"COMPLETED"
	);
	assert_eq!(
		run.context
			.events()
			.filter(|event| matches!(event, aidash_server::context::ContextEvent::Tool { .. }))
			.count(),
		4,
		"transport and schema errors each reach the next inference exactly once"
	);
	assert_eq!(
		source_hits.load(Ordering::SeqCst),
		3,
		"each permitted source is fetched once"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.snapshot(outside, &ACME, thread.id)
			.await)
		.await
		.unwrap()
		.messages
		.into_iter()
		.filter(|message| message.completion.is_some())
		.collect::<Vec<_>>()[0]
			.content,
		"Used alternate evidence"
	);
	assert!(
		!test_root(async |outside| store.events(outside, &ACME, 0, Some(thread.id), 100).await)
			.await
			.unwrap()
			.iter()
			.any(|event| event.kind == "execution.retrying")
	);
	drop(server);
	cleanup(store, &database_url, &schema).await;
}

/// #728: a statement the database cancels fails no Run. It waits and resumes.
#[rstest::rstest]
#[tokio::test]
async fn a_run_that_hits_a_statement_timeout_waits_and_completes(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
	#[from(upstream_fixtures::hits)] _source_hits: Arc<std::sync::atomic::AtomicUsize>,
	#[from(rejected_sources_router)]
	#[with(_source_hits.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	use aidash_server::harness::Harness;

	let (store, database_url, schema) = _store_fixture.clone().await.parts();
	let endpoint = server.url.clone();
	let federation = _federation.await.federation;
	federation
		.store
		.keyless
		.permit_origin_of(&endpoint)
		.unwrap();
	crate::common::register_entry(&federation.registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry("model", "web-model", json!({"provider":"openai_compatible","model_id":"fixture","endpoint":format!("{endpoint}/v1"),"context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}))).await;
	test_root(async |outside| federation
		.registry
		.register(outside, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), { let mut tool = entry(
			"tool",
			"web-fetch",
			json!({"registry_deployment":federation.config.deployment,"provider":"integration.http@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":format!("{endpoint}/evidence"),"replay":"read_only"}}),
		); tool.schema = json!({"type":"object","properties":{"url":{"type":"string","pattern":"^http://127\\.0\\.0\\.1:"}},"required":["url"],"additionalProperties":false}); tool })
		.await).await
		.unwrap();
	let agent = crate::common::register_entry(&federation.registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry("agent", "web-research", json!({"model":{"id":"web-model","version":"1.0.0"},"instructions":"Use available public evidence","bindings":[{"kind":"tool","target":{"registry_deployment":federation.config.deployment,"id":"web-fetch","version":"1.0.0"},"alias":"plugin_0","exposure":"eager","narrow":{}}],"remove_default":[]}))).await;
	let thread = store.create_thread(&ACME, "alice", "Waits").await.unwrap();
	// The first message of this test fails the way a fired statement limit does.
	let owner = common::owner_pool(store.pool.fixture_driver()).await;
	for ddl in [
		"CREATE SEQUENCE statement_timeouts",
		"CREATE FUNCTION fail_once() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN \
		 IF nextval('statement_timeouts') = 1 THEN \
		 RAISE EXCEPTION USING ERRCODE = '57014', MESSAGE = 'canceling statement due to statement timeout'; \
		 END IF; RETURN NEW; END $$",
		"CREATE TRIGGER fail_once BEFORE INSERT ON messages FOR EACH ROW EXECUTE FUNCTION fail_once()",
	] {
		sqlx::query(ddl).execute(&owner).await.unwrap();
	}
	let task = running_task(&federation, &agent, thread.id, None).await;
	let harness = Harness { federation };
	// Act: the retry is due a second after the failure.
	for _ in 0..80 {
		let progress = harness.worker_once().await.unwrap();
		if aidash_server::database::test_root(async |outside| {
			store.task(outside, &ACME, task.id).await
		})
		.await
		.unwrap()
		.status == aidash_server::domain::TaskStatus::Completed
		{
			break;
		}
		if !progress {
			tokio::time::sleep(std::time::Duration::from_millis(250)).await;
		}
	}
	// Assert
	let run = aidash_server::database::test_root(async |outside| store.runs(outside, &ACME).await)
		.await
		.unwrap()
		.remove(0);
	assert_eq!(
		run.phase().as_str(),
		"COMPLETED",
		"error={:?}, pending={}",
		run.causes,
		json!(run.state)["data"]
	);
	assert!(
		test_root(async |outside| store.events(outside, &ACME, 0, Some(thread.id), 100).await)
			.await
			.unwrap()
			.iter()
			.any(|event| event.kind == "execution.retrying"),
		"the Run waited instead of failing"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.snapshot(outside, &ACME, thread.id)
			.await)
		.await
		.unwrap()
		.messages
		.into_iter()
		.filter(|message| message.completion.is_some())
		.collect::<Vec<_>>()[0]
			.content,
		"Used alternate evidence"
	);
	owner.close().await;
	drop(server);
	cleanup(store, &database_url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn child_creation_and_parent_completion_are_serialized(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	let thread = store
		.create_thread(&ACME, "alice", "Children")
		.await
		.unwrap();
	let parent = running_task(&f, &agent, thread.id, None).await;
	let mut input = new_task();
	input.parent_id = Some(parent.id);
	let artifact =
		aidash_domain::deliverable::Completion::new(parent.id, "parent", "done".into(), None);
	let (child, completed) = tokio::join!(
		store.create_task(&ACME, thread.id, &input, "human", Some("child")),
		store.complete(
			&ACME,
			parent.id,
			parent.owner.as_deref().unwrap(),
			"parent",
			&artifact
		)
	);
	assert_ne!(child.is_ok(), completed.is_ok());
	if let Ok(child) = child {
		assert_eq!(
			aidash_server::database::test_root(async |outside| store
				.task(outside, &ACME, parent.id)
				.await)
			.await
			.unwrap()
			.status
			.as_str(),
			"RUNNING"
		);
		let cancelled = store
			.transition(
				&ACME,
				child.id,
				child.revision,
				"human",
				aidash_server::domain::TaskStatus::Cancelled,
			)
			.await
			.unwrap();
		store
			.abandon_task(&ACME, child.id, cancelled.revision, "No longer required")
			.await
			.unwrap();
		store
			.complete(
				&ACME,
				parent.id,
				parent.owner.as_deref().unwrap(),
				"parent",
				&artifact,
			)
			.await
			.unwrap();
		assert_eq!(
			store
				.create_task(&ACME, thread.id, &input, "human", Some("child"))
				.await
				.unwrap()
				.id,
			child.id
		);
	}
	assert!(
		store
			.create_task(&ACME, thread.id, &input, "human", Some("new-child"))
			.await
			.is_err()
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn skill_reads_fit_the_pending_request_budget_before_recording(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	crate::common::register_entry(&f.registry, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry(
			"skill",
			"bundled-skill",
			json!({"instructions":"Read references/guide.md","files":[{"path":"references/guide.md","content":format!("前置き{}", "界".repeat(3000))}]}),
		)).await;
	let mut agent = seed(&f.registry).await;
	agent.id = "skilled-agent".into();
	agent.binding_normalization = None;
	agent.config["bindings"] = json!([{"kind":"skill","target":{"registry_deployment":f.config.deployment,"id":"bundled-skill","version":"1.0.0"},"narrow":{}}]);
	crate::common::register_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		agent.clone(),
	)
	.await;
	let thread = store
		.create_thread(&ACME, "alice", "Skill read")
		.await
		.unwrap();
	let task = running_task(&f, &agent, thread.id, None).await;
	let response = aidash_server::provider::ModelResponse {
		tool_calls: vec![aidash_server::provider::ToolCall {
			id: "read-guide".into(),
			name: "skill_asset_read".into(),
			arguments: json!({"alias":aidash_domain::exposure::skill_alias("bundled-skill", &aidash_domain::exposure::CapabilityIdentity::Registry(aidash_domain::registry::bindings::QualifiedRef {registry_deployment:f.config.deployment.to_string(),id:"bundled-skill".into(),version:"1.0.0".into()})),"path":"references/guide.md","offset":3,"max_chars":8000}),
		}],
		..Default::default()
	};
	{
		let query_bind_1 = task.id;
		let query_bind_2 = common::tool_pending(
			json!({"response":response,"cursor":0,"request_tokens":7500,"request_window":10000}),
		);
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("phase"),
					reinhardt::query::Expr::cust("'TOOL_CALL'"),
				)
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(store.pool.fixture_driver())
		.await
	}
	.unwrap();
	aidash_server::harness::Harness {
		federation: f.clone(),
	}
	.worker_once()
	.await
	.unwrap();
	let run = aidash_server::database::test_root(async |outside| store.runs(outside, &ACME).await)
		.await
		.unwrap()
		.remove(0);
	let result = run
		.context
		.events()
		.find_map(|event| match event {
			aidash_server::context::ContextEvent::Tool { call, result, .. }
				if call.id == "read-guide" =>
			{
				Some(result)
			}
			_ => None,
		})
		.expect("skill_asset_read records its Tool result");
	assert_eq!(result["status"], "done", "{result}");
	let result = &result["data"];
	let text = result["content"].as_str().unwrap();
	assert!(!text.is_empty() && text.len() < 8000);
	assert_eq!(result["budget_limited"], true);
	assert_eq!(text, "界".repeat(text.chars().count()));
	assert_eq!(result["offset"], 3);
	assert_eq!(result["next_offset"], 3 + text.chars().count());
	assert!(json!(run.state)["data"]["request_tokens"].as_u64().unwrap() <= 10000);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn unavailable_tools_are_results_and_child_gating_advances_step(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let _tracing =
		tracing::subscriber::set_default(tracing_subscriber::fmt().with_test_writer().finish());
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	let thread = store
		.create_thread(&ACME, "alice", "Recovery")
		.await
		.unwrap();
	let parent = running_task(&f, &agent, thread.id, None).await;
	let response = aidash_server::provider::ModelResponse {
		tool_calls: vec![aidash_server::provider::ToolCall {
			id: "bad".into(),
			name: "missing_tool".into(),
			arguments: json!({}),
		}],
		..Default::default()
	};
	{
		let query_bind_1 = parent.id;
		let query_bind_2 = common::tool_pending(json!({"response":response,"cursor":0}));
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("phase"),
					reinhardt::query::Expr::cust("'TOOL_CALL'"),
				)
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let harness = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	harness.worker_once().await.unwrap();
	let run: Run = {
		let query_bind_1 = parent.id;
		aidash_server::database::query_as(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::ColumnRef::Asterisk),
				))
				.from(reinhardt::query::Alias::new("task_executions"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(store.pool.in_scope(&ACME))
		.await
	}
	.unwrap();
	assert_eq!(json!(run.state)["data"]["cursor"], 1);
	let result = run
		.context
		.events()
		.find_map(|event| match event {
			aidash_server::context::ContextEvent::Tool { call, result, .. } if call.id == "bad" => {
				Some(result)
			}
			_ => None,
		})
		.expect("the unavailable Tool still records a result");
	assert_eq!(result["status"], "rejected", "{result}");
	assert!(
		result["error"].to_string().contains("missing_tool"),
		"{result}"
	);
	let mut input = new_task();
	input.parent_id = Some(parent.id);
	let child = store
		.create_task(&ACME, thread.id, &input, "human", None)
		.await
		.unwrap();
	// A child somebody is running holds the parent. (An open child nobody has
	// started is an Unassigned Task: the model is told about it instead.)
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(child.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("status", "RUNNING")
				.value("owner", "human")
				.value_expr(
					Alias::new("revision"),
					Expr::col("revision").add(Expr::value(1_i64)),
				)
				.and_where(Expr::col("id").eq(Expr::value(child.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let child = aidash_server::database::test_root(async |outside| {
		store.task(outside, &ACME, child.id).await
	})
	.await
	.unwrap();
	final_response(&store, parent.id).await;
	harness.worker_once().await.unwrap();
	let waiting =
		aidash_server::database::test_root(async |outside| store.run(outside, &ACME, run.id).await)
			.await
			.unwrap();
	assert_eq!(waiting.phase().as_str(), "WAITING");
	assert_eq!(waiting.step, run.step + 1);
	let child = store
		.transition(
			&ACME,
			child.id,
			child.revision,
			"human",
			aidash_server::domain::TaskStatus::Cancelled,
		)
		.await
		.unwrap();
	store
		.abandon_task(&ACME, child.id, child.revision, "No longer required")
		.await
		.unwrap();
	let response = aidash_server::provider::ModelResponse {
		text: "A different final result after the child settled".into(),
		..Default::default()
	};
	{
		let query_bind_1 = run.id;
		let query_bind_2 = common::tool_pending(
			json!({"response":response,"response_epoch":waiting.step,"cursor":0}),
		);
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("phase"),
					reinhardt::query::Expr::cust("'TOOL_CALL'"),
				)
				.value_expr(
					reinhardt::query::Alias::new("pending"),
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
		.execute(store.pool.fixture_driver())
		.await
	}
	.unwrap();
	harness.worker_once().await.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &ACME, parent.id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"COMPLETED"
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_agent_runs_only_on_a_node_that_approved_it(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	common::approve_agent(&f, "acme", &agent).await;
	let first = common::default_node(&f.store, "acme").await;
	let second_name = common::second_node_in(f.store.pool.fixture_driver(), "acme").await;
	let second = f.store.deployment.node(second_name.clone());
	assert_ne!(first, second);
	let thread = f
		.store
		.create_thread(&ACME, "alice", "Build")
		.await
		.unwrap();
	let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::Threads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			thread.id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("node", second_name.as_str())
				.and_where(Expr::col("id").eq(Expr::value(thread.id)));
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let task = f
		.store
		.create_task(&ACME, thread.id, &new_task(), "human", None)
		.await
		.unwrap();

	assert!(
		common::subject_claim(&f, "acme", &task, &agent)
			.await
			.is_err(),
		"an approval on the first Node does not stand for the second"
	);
	assert!(
		aidash_server::database::test_root(async |outside| f.store.runs(outside, &ACME).await)
			.await
			.unwrap()
			.iter()
			.all(|run| run.task_id != task.id)
	);

	common::approve_agent_on(&f, "acme", &agent, &second).await;
	common::subject_claim(&f, "acme", &task, &agent)
		.await
		.expect("the second Node approved the agent");
	let run =
		aidash_server::database::test_root(async |outside| f.store.runs(outside, &ACME).await)
			.await
			.unwrap()
			.into_iter()
			.find(|run| run.task_id == task.id)
			.expect("the claim queues a Run");
	assert_eq!(run.node, second_name);
	assert_eq!(run.home_node, second.to_string());
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn registry_event_and_conversation_creation_roll_back_as_units(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::default(), aidash_server::sse::Service::new(aidash_server::sse::Settings::default()), Arc::new(|router| router), _federation.clone())]
	_application: common::ApplicationFixture,
	http_client: reqwest::Client,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	common::approve_agent(&f, "acme", &agent).await;
	let token = common::tenant_token(&store, "acme").await;
	let app = _application.application.clone();
	// Simulate an event insertion failure after the primary mutation.
	// SeaQuery cannot add a CHECK constraint to an existing table.
	// Only the table owner can add a constraint; the server role holds DML.
	let owner = common::owner_pool(store.pool.fixture_driver()).await;
	sqlx::query(
		"ALTER TABLE events ADD CONSTRAINT reject_registration CHECK(kind <> 'registry.registered')",
	)
	.execute(&owner)
	.await
	.unwrap();
	let response = http_client
		.request(Method::POST, app.url("/api/registry"))
		.header("authorization", format!("Bearer {token}"))
		.header("content-type", "application/json")
		.body(
			serde_json::to_string(&entry("skill", "rollback", json!({"instructions":"test"})))
				.unwrap(),
		)
		.send()
		.await
		.unwrap();
	let status = response.status();
	let body = response.text().await.unwrap();
	// Unexpected persistence failures keep the existing HTTP 500 envelope while
	// the primary mutation and its event roll back together.
	assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
	assert!(
		aidash_server::database::test_root(async |outside| Registry::new(
			store.pool.clone(),
			&store.deployment
		)
		.unwrap()
		.get(outside, ACME.tenant_name().unwrap(), "rollback", "1.0.0")
		.await)
		.await
		.is_err()
	);
	// SeaQuery cannot add a CHECK constraint to an existing table.
	sqlx::query(
		"ALTER TABLE events ADD CONSTRAINT reject_conducted CHECK(kind <> 'thread.created')",
	)
	.execute(&owner)
	.await
	.unwrap();
	let response=http_client.request(Method::POST, app.url("/api/threads"))
		.header("authorization", format!("Bearer {token}"))
		.header("content-type","application/json")
		.body(json!({"request":"Must roll back","task_model":{"model":{"id":"model","version":"1.0.0"}}}).to_string())
		.send().await.unwrap();
	assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
	assert!(
		test_root(async |outside| store.threads(outside, &ACME).await)
			.await
			.unwrap()
			.is_empty()
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn oversized_outbox_payload_publishes_a_reference_without_blocking_later_events(
	#[future(awt)]
	#[from(test_environment)]
	_test_environment: std::sync::Arc<TestEnvironment>,
	#[from(outbox_store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let mut f = _federation.await.federation;
	f.config.nats_url = _test_environment.nats_url.clone();
	let bus = aidash_server::bus::EventBus::connect(&f.config.nats_url, store.deployment.as_str())
		.await
		.unwrap();
	let poison = test_root(async |outside| {
		store
			.emit(
				outside,
				&ACME,
				None,
				"large",
				json!({"text":"x".repeat(2_000_000)}),
			)
			.await
	})
	.await
	.unwrap();
	let healthy = test_root(async |outside| {
		store
			.emit(outside, &ACME, None, "small", json!({"ok":true}))
			.await
	})
	.await
	.unwrap();
	assert_eq!(bus.publish_once(&f).await.unwrap(), 2);
	let row: (bool, Option<String>) = {
		let query_bind_1 = poison.id;
		sqlx::query_as(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("published_at IS NOT NULL"))
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("publish_error")),
				))
				.from(reinhardt::query::Alias::new("events"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert!(row.0);
	assert!(row.1.is_none());
	let stream = bus.context.get_stream(&bus.stream_name).await.unwrap();
	let mut saw_reference = false;
	for sequence in 1..=2 {
		let message = stream.get_raw_message(sequence).await.unwrap();
		let envelope: serde_json::Value = serde_json::from_slice(&message.payload).unwrap();
		if envelope["id"] == poison.id.to_string() {
			assert!(envelope.get("data").is_none());
			assert_eq!(
				envelope["dataref"],
				format!("/api/events?after={}", poison.sequence - 1)
			);
			let replay = test_root(async |outside| {
				store
					.events(outside, &ACME, poison.sequence - 1, None, 500)
					.await
			})
			.await
			.unwrap();
			assert_eq!(
				replay.iter().find(|e| e.id == poison.id).unwrap().data,
				poison.data
			);
			saw_reference = true;
		} else {
			assert_eq!(envelope["id"], healthy.id.to_string());
			assert_eq!(envelope["data"], healthy.data);
		}
	}
	assert!(saw_reference);
	assert_eq!(bus.publish_once(&f).await.unwrap(), 0);
	assert!(
		{
			let query_bind_1 = healthy.id;
			sqlx::query_scalar::<_, bool>(
				&reinhardt::query::Query::select()
					.expr(reinhardt::query::Expr::cust("published_at IS NOT NULL"))
					.from(reinhardt::query::Alias::new("events"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.fetch_one(store.pool.fixture_driver())
			.await
		}
		.unwrap()
	);
	bus.context.delete_stream(&bus.stream_name).await.unwrap();
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn recovery_publishes_reconciliation_marker_with_the_request(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	// The unreachable tool endpoint stays permitted so it keeps failing to connect.
	f.store
		.keyless
		.permit_origin_of("http://127.0.0.1:9")
		.unwrap();
	let mut agent = seed(&f.registry).await;
	test_root(async |outside| f.registry
		.register(outside, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry(
			"tool",
			"unsafe-http",
			json!({"registry_deployment":f.config.deployment,"provider":"integration.http@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","narrow":{},"transport":{"transport":"http","endpoint":"http://127.0.0.1:9","replay":"unsafe"}}),
		))
		.await).await
		.unwrap();
	agent.id = "unsafe-agent".into();
	agent.binding_normalization = None;
	agent.config["bindings"] = json!([{"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"unsafe-http","version":"1.0.0"},"alias":"plugin_0","narrow":{},"exposure":"eager"}]);
	crate::common::register_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		agent.clone(),
	)
	.await;
	let thread = store
		.create_thread(&ACME, "alice", "Reconcile")
		.await
		.unwrap();
	let task = running_task(&f, &agent, thread.id, None).await;
	let response = aidash_server::provider::ModelResponse {
		tool_calls: vec![aidash_server::provider::ToolCall {
			id: "unsafe".into(),
			name: "plugin_0".into(),
			arguments: json!({}),
		}],
		..Default::default()
	};
	{
		let query_bind_1 = task.id;
		let query_bind_2 = common::tool_pending(json!({"response":response,"cursor":0}));
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("phase"),
					reinhardt::query::Expr::cust("'TOOL_CALL'"),
				)
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let worker = Uuid::new_v4();
	let run = store.lease_run(worker, 30).await.unwrap().unwrap();
	let key = format!("{}:0:0", run.id);
	store
		.invocation_start(&ACME, &run, worker, &key, "plugin_0", &json!({}), false)
		.await
		.unwrap();
	{
		let query_bind_1 = run.id;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("run_leases"))
				.value_expr(
					reinhardt::query::Alias::new("until"),
					reinhardt::query::Expr::cust("CURRENT_TIMESTAMP - INTERVAL '1 SECOND'"),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(run_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(store.pool.fixture_driver())
		.await
	}
	.unwrap();
	aidash_server::harness::Harness { federation: f }
		.worker_once()
		.await
		.unwrap();
	let current =
		aidash_server::database::test_root(async |outside| store.run(outside, &ACME, run.id).await)
			.await
			.unwrap();
	let request = request_id(&current);
	assert_eq!(json!(current.state)["data"]["key"], key);
	assert!(matches!(
		store.answer(&ACME, request, json!("done")).await,
		Err(aidash_server::Error::Invalid(_))
	));
	store
		.answer(&ACME, request, json!({"result":"verified"}))
		.await
		.unwrap();
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn agent_tools_attach_children_and_clusters_are_no_longer_registered(
	#[from(store)] _store_fixture: StoreFuture,
	#[from(federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	// Clusters are retired (#1019): even one naming an existing Agent is refused.
	for coordinator in ["missing", "model", "research"] {
		assert!(
			test_root(async |outside| f
				.registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
					entry(
						"cluster",
						coordinator,
						json!({"coordinator":{"id":coordinator,"version":"1.0.0"}})
					)
				)
				.await)
			.await
			.is_err()
		);
	}
	let acme = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	crate::common::register_entry(&f.registry, &acme, entry(
				"tool",
				"delegate-tool",
				json!({"registry_deployment":f.config.deployment,"provider":"integration.agent@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","narrow":{},"transport":{"transport":"agent","node_id":f.config.deployment,"agent":{"id":agent.id,"version":agent.version}}}),
			)).await;
	let delegating = crate::common::register_entry(&f
		.registry, &acme, entry(
				"agent",
				"delegating",
				json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Delegate","bindings":[{"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"delegate-tool","version":"1.0.0"},"alias":"plugin_0","narrow":{},"exposure":"eager"}],"remove_default":[]}),
			)).await;
	common::approve_agent(&f, "acme", &agent).await;
	let thread = store
		.create_thread(&ACME, "alice", "Agent tool")
		.await
		.unwrap();
	let task = running_task(&f, &delegating, thread.id, None).await;
	let response = aidash_server::provider::ModelResponse {
		tool_calls: [
			json!({"title":"Child","description":"Delegated work"}),
			json!({"title":"Child","description":"Delegated work","parent_id":null}),
		]
		.into_iter()
		.enumerate()
		.map(|(index, arguments)| aidash_server::provider::ToolCall {
			id: index.to_string(),
			name: "plugin_0".into(),
			arguments,
		})
		.collect(),
		..Default::default()
	};
	{
		let query_bind_1 = task.id;
		let query_bind_2 = common::tool_pending(json!({"response":response,"cursor":0}));
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("phase"),
					reinhardt::query::Expr::cust("'TOOL_CALL'"),
				)
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(task_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let harness = aidash_server::harness::Harness { federation: f };
	let children = async || -> Vec<Option<Uuid>> {
		let query_bind_1 = thread.id;
		let query_bind_2 = task.id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.column(reinhardt::query::Alias::new("parent_id"))
				.from(reinhardt::query::Alias::new("tasks"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(thread_id = ? AND id <> ?)".to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
					],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_all(store.pool.fixture_driver())
		.await
		.unwrap()
	};
	for _ in 0..6 {
		if children().await.len() == 2 {
			break;
		}
		harness.worker_once().await.unwrap();
	}
	assert_eq!(children().await, vec![Some(task.id); 2]);
	let delegated: i64 = {
		let query_bind_1 = task.id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from_as(reinhardt::query::Alias::new("task_executions"), reinhardt::query::Alias::new("r"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(r.task_id IN (SELECT id FROM tasks WHERE parent_id = ?) AND r.agent_id = 'research')"
						.to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(delegated, 2, "each child is delegated to the bound agent");
	cleanup(store, &url, &schema).await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

use reinhardt::query::SimpleExpr;

fn request_id(run: &Run) -> Uuid {
	let RunState::Waiting(waiting) = &run.state else {
		panic!("expected waiting execution")
	};
	waiting
		.request_id()
		.expect("expected waiting human request")
}

#[path = "postgres/typed_state.rs"]
mod typed_state;
#[path = "postgres/unassigned.rs"]
mod unassigned;

#[rstest::fixture]
fn successful_tool_retry_resets_the_next_invocation_budget_router() -> Arc<Router> {
	Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/",
				http::Method::POST,
				reply(|request: reinhardt::Request| {
					let input = request.json::<serde_json::Value>().unwrap();
					async move {
						if input["call"] == 1 {
							reinhardt::Response::new(StatusCode::OK)
								.with_json(&json!({"saved":true}))
								.unwrap()
						} else {
							reinhardt::Response::new(StatusCode::SERVICE_UNAVAILABLE)
								.with_json(&json!({"error":"temporary failure"}))
								.unwrap()
						}
					}
				}),
			)
			.into_server_router(),
	)
}

#[fixture]
fn rejected_sources_router(
	#[from(upstream_fixtures::hits)] source_hits: Arc<std::sync::atomic::AtomicUsize>,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/evidence", http::Method::POST, reply(move |request: reinhardt::Request| {
            let body = request.json::<serde_json::Value>().unwrap();
            let hits = source_hits.clone();
            async move {
                hits.fetch_add(1,Ordering::SeqCst);
                let url = reqwest::Url::parse(body["url"].as_str().unwrap()).unwrap();
                let result = match url.path() {
                    "/blocked" => json!({"ok":false,"error":{"kind":"source_status","status":403}}),
                    "/missing" => json!({"ok":false,"error":{"kind":"source_status","status":404}}),
                    "/alternate" => json!({"ok":true,"text":"Alternate evidence"}),
                    _ => panic!("unexpected source"),
                };
                reinhardt::Response::ok().with_json(&result).unwrap()
            }
        }))
.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let body = request.json::<serde_json::Value>().unwrap();
			let endpoint = format!("http://{}", request.headers["host"].to_str().unwrap());
let forbidden_host = format!("http://localhost:{}/blocked", reqwest::Url::parse(&endpoint).unwrap().port().unwrap());
			async move {
				let context: serde_json::Value = crate::common::captured_context(&body);
				let history: Vec<_> = context["history"].as_array().unwrap().iter().filter(|event|event.get("call").is_some()).collect();
				let next = match history.len() {
					0 => Some(format!("{endpoint}/blocked")),
					1 => {
						assert_eq!(history[0]["result"]["data"]["ok"], false);
						assert_eq!(history[0]["result"]["data"]["error"]["kind"], "source_status");
						assert_eq!(history[0]["result"]["data"]["error"]["status"], 403);
						Some(format!("{endpoint}/missing"))
					}
					2 => {
						assert_eq!(history[1]["result"], json!({"status":"done","data":{"ok":false,"error":{"kind":"source_status","status":404}}}));
						Some(format!("{endpoint}/alternate"))
					}
					3 => {
						assert_eq!(history[2]["result"]["data"]["text"], "Alternate evidence");
						Some(forbidden_host)
					}
					4 => {
						assert!(history[3]["result"]["error"]["quotes"][0]["text"].as_str().unwrap().contains("expected a string matching"));
						None
					}
					_ => panic!("unexpected inference after final response"),
				};
				let message = if let Some(url) = next {
					json!({"role":"assistant","content":null,"tool_calls":[{"id":format!("fetch-{}",history.len()),"type":"function","function":{"name":"plugin_0","arguments":json!({"url":url}).to_string()}}]})
				} else {
					json!({"role":"assistant","content":"Used alternate evidence"})
				};
				reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":if message.get("tool_calls").is_some() {"tool_calls"} else {"stop"},"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
			}
		})).into_server_router())
}

#[fixture]
fn authenticated_runtime(
	#[from(store)] store_fixture: StoreFuture,
	http_client: reqwest::Client,
) -> common::RuntimeFuture {
	async move {
		let store_fixture = store_fixture.await;
		let mut runtime = store_fixture.runtime;
		let store = store_fixture.store;
		runtime.federation.store = store.clone();
		runtime.federation.registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
		runtime.federation.config = Config {
			smtp: None,
			scratch_policy: Default::default(),
			egress_prices: Default::default(),
			credential_max_seconds: 90 * 24 * 60 * 60,
			deployment: store.deployment.clone(),
			endpoint: "http://127.0.0.1:18080".into(),
			database_url: runtime.url.clone(),
			database_auth_mode: aidash_domain::workload::DatabaseAuthMode::Local,
			expected_database_role: None,
			nats_url: "nats://127.0.0.1:42270".into(),

			web_dir: "web/dist".into(),
			lease_seconds: 30,
			tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
				aidash_domain::offering::Offering::SelfHosted,
			),
			demo_data: false,
			oidc: None,
			sign_in: None,
			marketplace: aidash_server::config::marketplace::MarketplaceSettings {
				endpoint: None,
				connections: Vec::new(),
				poll_seconds: 60,
			},
			common_auth: None,
			common_issuers: None,
			federation: true,
			deployment_key: None,
			tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
			preview: None,
			dashboard_origin: "http://localhost:3000".into(),
			transaction_seed_key: [7; 32],
			upload_expiry_seconds: 86_400,
		};
		runtime.federation.client = http_client;
		runtime
	}
	.boxed()
	.shared()
}
#[path = "postgres/inference_usage.rs"]
mod inference_usage;

#[rstest::fixture]
fn outbox_store(#[from(common::runtime)] runtime: common::RuntimeFuture) -> StoreFuture {
	let node = format!("aidash://outbox-{}", Uuid::new_v4().simple());
	store(&node, runtime)
}

#[rstest::rstest]
#[tokio::test]
async fn local_run_admission_yields_to_an_uncommitted_terminal_transition(
	#[future(awt)]
	#[from(store)]
	_store_fixture: StoreFixture,
) {
	use reinhardt::query::ExprTrait as _;
	use tokio::time::{Duration, timeout};

	let (store, url, schema) = _store_fixture.parts();
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	let agent = seed(&registry).await;
	let owner = qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
		&agent.id,
		&agent.version,
	);
	let thread = store
		.create_thread(&ACME, "alice", "Admission")
		.await
		.unwrap();
	for commit in [true, false] {
		let task = store
			.create_task(&ACME, thread.id, &new_task(), "alice", None)
			.await
			.unwrap();
		let mut ending = store.control_pool.begin_elsewhere(&ACME).await.unwrap();
		// Fire the terminal gate with no Run to lock. Inserting the first Run
		// must participate even though task_executions has no local Task FK.
		let change = aidash_server::database::lock_order::execute_update_for_mode(
			&mut *ending,
			aidash_server::database::lock_order::LockResource::Tasks,
			vec![aidash_server::database::lock_order::LockKey::Uuid(task.id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("status", "CANCELLED")
					.value("owner", "alice")
					.value("revision", task.revision + 1)
					.and_where(Expr::col("id").eq(Expr::value(task.id)));
			},
		)
		.await
		.unwrap();
		assert_eq!(change, 1);
		let claim = || {
			aidash_server::database::test_root(async |outside| {
				store
					.claim(outside, &ACME, task.id, task.revision, &owner, &agent)
					.await
			})
		};
		let error = timeout(Duration::from_secs(5), claim())
			.await
			.unwrap()
			.unwrap_err();
		assert!(error.has_database_code("55P03"), "{error:?}");
		if commit {
			ending.commit().await.unwrap();
			assert!(matches!(
				claim().await,
				Err(aidash_server::Error::Conflict(_))
			));
			assert_eq!(
				aidash_server::database::test_root(async |outside| store
					.task(outside, &ACME, task.id)
					.await)
				.await
				.unwrap()
				.status,
				TaskStatus::Cancelled
			);
		} else {
			ending.rollback().await.unwrap();
			claim().await.unwrap();
			assert!(matches!(
				claim().await,
				Err(aidash_server::Error::Conflict(_))
			));
		}
		let runs =
			aidash_server::database::test_root(async |outside| store.runs(outside, &ACME).await)
				.await
				.unwrap();
		assert_eq!(
			runs.iter().filter(|run| run.task_id == task.id).count(),
			usize::from(!commit)
		);
	}
	cleanup(store, &url, &schema).await;
}
