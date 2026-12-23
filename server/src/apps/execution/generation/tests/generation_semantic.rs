#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use common::upstream_fixtures;
use futures_util::{
	FutureExt,
	future::{BoxFuture, Shared},
};
use upstream_fixtures::{async_upstream, reply};
#[path = "../../tests/support/worker_process.rs"]
mod worker_process;
use worker_process::WorkerProcess;
#[path = "../../tests/support/fixtures.rs"]
mod common;

use aidash_server::{federation::Federation, harness::Harness, semantic};

use common::cleanup;
use reinhardt::query::ExprTrait as _;
use serde_json::{Value, json};
use std::sync::{
	Arc,
	atomic::{AtomicBool, AtomicUsize, Ordering},
};
use uuid::Uuid;

/// The Tenant Subject the fixture's token authenticates: store-level memory
/// reads act as it, since a Deployment Administrator holds no Tenant content
/// authority (#484).
async fn subject_actor(fixture: &Fixture) -> aidash_server::authorization::identity::Actor {
	aidash_server::authorization::Authorization {
		pool: fixture.f.store.pool.clone(),
	}
	.authenticate(&fixture.token)
	.await
	.expect("the fixture's Subject Credential authenticates")
}

#[derive(Clone)]
struct Fixture {
	f: Federation,
	url: String,
	schema: String,
	app: common::TestApplication,
	token: String,
	thread: Uuid,
	index: Value,
	job: Value,
	embeddings: Arc<AtomicUsize>,
	inference: Arc<AtomicUsize>,
	response_mode: Arc<AtomicUsize>,
	remember: Arc<AtomicUsize>,
	advance_query: Arc<AtomicBool>,
	derivations: Arc<AtomicUsize>,
	embedding_started: Arc<tokio::sync::Notify>,
	server: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	memory_recovery_directory: Arc<tempfile::TempDir>,
}
impl Fixture {
	async fn generated_run(&self) -> aidash_domain::Run {
		self.f
			.store
			.runs(&TEST_FIXTURE)
			.await
			.unwrap()
			.into_iter()
			.find(|run| run.agent_id == self.job["agent_id"].as_str().unwrap())
			.unwrap()
	}

	async fn drive_with_new_queries(&self) {
		self.advance_query.store(true, Ordering::SeqCst);
		self.drive().await;
	}

	async fn drive(&self) {
		// Native Bank retrieval and generated-origin accounting span several real
		// database/provider turns, also under parallel coverage. This bounded
		// fixture deadline is not a runtime latency SLO.
		let settled = tokio::time::timeout(std::time::Duration::from_secs(90), async {
			let worker = Harness {
				federation: self.f.clone(),
			};
			let mut last_query_turn = None;
			loop {
				worker.worker_once().await.unwrap();
				let run = self.generated_run().await;
				let turn = self.inference.load(Ordering::SeqCst);
				if self.advance_query.load(Ordering::SeqCst)
					&& waiting_for_query_input(&run)
					&& last_query_turn != Some(turn)
				{
					self.send_query_input(run.id, turn).await;
					last_query_turn = Some(turn);
				}
				if matches!(run.phase().as_str(), "COMPLETED" | "FAILED" | "CANCELLED")
					|| run.control == aidash_server::domain::RunControl::Paused
				{
					break;
				}
				tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			}
		})
		.await;
		if settled.is_err() {
			let states: Vec<_> = self
				.f
				.store
				.runs(&TEST_FIXTURE)
				.await
				.unwrap()
				.into_iter()
				.map(|run| {
					let phase = run.phase();
					(run.agent_id, phase, run.control)
				})
				.collect();
			panic!(
				"generated execution did not settle in 90s: {states:?}; embedding calls={}, inference calls={}",
				self.embeddings.load(Ordering::SeqCst),
				self.inference.load(Ordering::SeqCst)
			);
		}
	}
	async fn send_query_input(&self, run: Uuid, turn: usize) {
		// Native reuses a retrieval across ordinary tool rounds. Change the
		// accepted inputs to force the next turn to reserve a new embedding.
		let (status, body) = common::post(
			&self.app,
			&self.token,
			&format!("/api/executions/{run}/message"),
			json!({"content":format!("Research another vehicle example after model turn {turn}.")}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}

	async fn remember(&self) -> Uuid {
		self.remember_source(1).await
	}
	async fn remember_source(&self, ordinal: usize) -> Uuid {
		self.remember.store(ordinal, Ordering::SeqCst);
		// Match drive's coverage allowance: native context and generated-origin
		// checks span multiple worker turns and real database/provider boundaries.
		let persisted = tokio::time::timeout(std::time::Duration::from_secs(90), async {
			let worker = Harness {
				federation: self.f.clone(),
			};
			loop {
				worker.worker_once().await.unwrap();
				let entry: Option<Uuid> = sqlx::query_scalar(
					&reinhardt::query::Query::select()
						.expr(reinhardt::query::SimpleExpr::from(
							reinhardt::query::Expr::col(reinhardt::query::Alias::new("id")),
						))
						.from(reinhardt::query::Alias::new("memory_units"))
						.and_where(reinhardt::query::Expr::col("kind").eq("experience"))
						.and_where(
							reinhardt::query::Expr::col("id")
								.eq(reinhardt::query::Expr::value(remembered_id(ordinal))),
						)
						.limit(1)
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.fetch_optional(self.f.store.pool.fixture_driver())
				.await
				.unwrap();
				if let Some(entry) = entry {
					break entry;
				}
				tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			}
		})
		.await;
		if persisted.is_err() {
			let states: Vec<_> = self
				.f
				.store
				.runs(&TEST_FIXTURE)
				.await
				.unwrap()
				.into_iter()
				.map(|run| {
					let phase = run.phase();
					(run.agent_id, phase, run.control, run.causes)
				})
				.collect();
			panic!(
				"memory_mutate did not persist source {ordinal} within 90s; runs={states:?}; embedding calls={}, inference calls={}",
				self.embeddings.load(Ordering::SeqCst),
				self.inference.load(Ordering::SeqCst)
			);
		}
		persisted.unwrap()
	}
	async fn usage(&self) -> Value {
		let (status, value) = common::get(
			&self.app,
			&self.token,
			&format!(
				"/api/generation/acme/requests/{}/usage",
				self.job["id"].as_str().unwrap()
			),
		)
		.await;
		assert_eq!(status, 200, "{value}");
		value
	}
	async fn dispose(self) {
		let collections: Vec<(String, Value)> = sqlx::query_as(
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
		.fetch_all(self.f.store.pool.fixture_driver())
		.await
		.unwrap();
		for (collection, config) in collections {
			semantic::backend::delete_collection(
				&self.f.store,
				&serde_json::from_value(config).unwrap(),
				&collection,
			)
			.await
			.unwrap();
		}
		drop(self.server);
		cleanup(self.f, &self.url, &self.schema).await;
	}
}

fn remembered_id(ordinal: usize) -> Uuid {
	match ordinal {
		1 => Uuid::parse_str("fed375fe-6450-4768-8fa7-cc1af172b333").unwrap(),
		2 => Uuid::parse_str("fed375fe-6450-4768-8fa7-cc1af172b334").unwrap(),
		_ => panic!("unknown generated memory fixture ordinal"),
	}
}

fn waiting_for_query_input(run: &aidash_domain::Run) -> bool {
	use aidash_domain::run_state::{RunState, WaitingState};
	matches!(&run.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::TaskWait { .. }))
}

#[rstest::rstest]
#[tokio::test]
async fn generated_semantic_context_without_embedding_approval_never_calls_provider(
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(None, Some(2), false, false)]
	semantic_fixture_1: Fixture,
) {
	let fixture = semantic_fixture_1;
	fixture.drive().await;
	let observed = (
		fixture.embeddings.load(Ordering::SeqCst),
		fixture.inference.load(Ordering::SeqCst),
	);
	fixture.dispose().await;
	assert_eq!(
		observed,
		(1, 0),
		"a thread index cannot authorize or fund a generated Agent's embedding request"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn generated_embeddings_are_pinned_reserved_and_limited_with_reported_usage(
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(Some(2), Some(2), false, false)]
	semantic_fixture_1: Fixture,
) {
	let fixture = semantic_fixture_1;
	let (_, policies) = common::get(
		&fixture.app,
		&fixture.token,
		"/api/generation/acme/policies",
	)
	.await;
	let mut spec = policies[0]["spec"].clone();
	spec["embedding"] = Value::Null;
	let (status, value) = common::post(
		&fixture.app,
		&fixture.token,
		"/api/generation/acme/policies/semantic",
		json!({"expected_revision":1,"spec":spec}),
	)
	.await;
	assert_eq!(status, 200, "{value}");
	fixture.drive_with_new_queries().await;
	assert_eq!(fixture.embeddings.load(Ordering::SeqCst), 3);
	assert_eq!(fixture.inference.load(Ordering::SeqCst), 2);
	let usage = fixture.usage().await;
	assert_eq!(usage["embedding_calls"], 2);
	assert_eq!(usage["embedding_call_limit"], 2);
	assert_eq!(
		usage["used_tokens"], 28,
		"two embedding and inference results add their reported tokens"
	);
	aidash_server::generation::provision::reconcile(&fixture.f)
		.await
		.unwrap();
	let (_, policies) = common::get(
		&fixture.app,
		&fixture.token,
		"/api/generation/acme/policies",
	)
	.await;
	assert_eq!(policies[0]["allocated_embedding_calls"], 2);
	assert!(policies[0].get("allocated_tokens").is_none());
	fixture.dispose().await;
}

#[rstest::rstest]
#[tokio::test]
async fn missing_embedding_usage_records_no_tokens_and_expired_agents_make_no_call(
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(Some(1), None, false, false)]
	semantic_fixture_1: Fixture,
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(Some(2), Some(2), false, false)]
	semantic_fixture_2: Fixture,
) {
	let fixture = semantic_fixture_1;
	fixture.drive_with_new_queries().await;
	let usage = fixture.usage().await;
	assert_eq!(usage["embedding_calls"], 1);
	assert_eq!(usage["used_tokens"], 12);
	assert_eq!(fixture.embeddings.load(Ordering::SeqCst), 2);
	fixture.dispose().await;
	let fixture = semantic_fixture_2;
	sqlx::query(
		&reinhardt::query::Query::update()
			.table(reinhardt::query::Alias::new("generation_requests"))
			.value_expr(
				reinhardt::query::Alias::new("expires_at"),
				reinhardt::query::Expr::cust("CLOCK_TIMESTAMP() - INTERVAL '1 SECOND'"),
			)
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.execute(fixture.f.store.pool.fixture_driver())
	.await
	.unwrap();
	fixture.drive().await;
	assert_eq!(fixture.embeddings.load(Ordering::SeqCst), 1);
	assert_eq!(fixture.inference.load(Ordering::SeqCst), 0);
	assert_eq!(fixture.usage().await["embedding_calls"], 0);
	fixture.dispose().await;
}

#[rstest::rstest]
#[case("catalog")]
#[case("policy")]
// A Thread index no longer names its embedding: the Tenant's embedding
// settings choose it, so the former "index" case has nothing to change.
#[tokio::test]
async fn generated_embedding_catalog_policy_and_provider_changes_cannot_increase_authority(
	#[case] reason: &str,
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(Some(2), Some(2), false, false)]
	semantic_fixture_1: Fixture,
) {
	let fixture = semantic_fixture_1;
	if reason == "catalog" {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::authorization::Authorization {
				pool: fixture.f.store.pool.clone(),
			}
			.set_catalog(
				outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&aidash_server::registry::EntityRef {
					id: "embedding".into(),
					version: "1.0.0".into(),
				},
				1,
				false,
				"deployment_administrator",
			)
			.await
		}))
		.await
		.unwrap();
	} else if reason == "policy" {
		let authorization = aidash_server::authorization::Authorization {
			pool: fixture.f.store.pool.clone(),
		};
		let snapshot = authorization.snapshot("acme").await.unwrap();
		let mut bundle = json!(snapshot.bundle);
		bundle["policies"].as_array_mut().unwrap().push(json!({"id":"deny-embedding","effect":"deny","subjects":{"ids":["alice"]},"actions":["embedding.invoke"],"resources":{"kinds":["embedding"]}}));
		authorization
			.replace(
				"acme",
				snapshot.revision,
				serde_json::from_value(bundle).unwrap(),
				"deployment_administrator",
			)
			.await
			.unwrap();
	}
	let before = fixture.embeddings.load(Ordering::SeqCst);
	fixture.drive().await;
	assert_eq!(
		fixture.embeddings.load(Ordering::SeqCst),
		before,
		"{reason}"
	);
	assert_eq!(fixture.inference.load(Ordering::SeqCst), 0, "{reason}");
	assert_eq!(fixture.usage().await["embedding_calls"], 0, "{reason}");
	fixture.dispose().await;
}

#[rstest::rstest]
#[tokio::test]
async fn background_indexing_retains_failed_charges_across_recovery_and_cannot_overspend(
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(Some(2), Some(2), false, false)]
	semantic_fixture_1: Fixture,
) {
	use reinhardt::query::{Alias, Expr, IntoIden, PostgresQueryBuilder, Query, SimpleExpr};
	let fixture = semantic_fixture_1;
	let entry = fixture.remember().await;
	let before = fixture.usage().await;
	assert_eq!(before["embedding_calls"], 1);
	fixture.response_mode.store(1, Ordering::SeqCst);
	// Stop the independent durable reservation after the indexer has read its
	// source. Maintenance must not acquire the thread writer in this window:
	// it could wait for those source locks while the reservation waits for the
	// thread foreign-key lock held by maintenance.
	let request: Uuid = fixture.job["id"].as_str().unwrap().parse().unwrap();
	let mut budget_barrier = fixture
		.f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::query_one(
		&mut *budget_barrier,
		aidash_server::database::lock_order::LockResource::GenerationBudgets,
		vec![aidash_server::database::lock_order::LockKey::Uuid(request)],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("request_id"))
			.from(Alias::new("generation_budgets"))
			.and_where(Expr::col("request_id").eq(Expr::value(request)))
			.to_owned(),
	)
	.await
	.unwrap();
	let barrier_pid: i32 = aidash_server::database::native::query_scalar(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				Alias::new("pg_backend_pid").into_iden(),
				vec![],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *budget_barrier)
	.await
	.unwrap();
	// sweep also performs native retention, purge, and durable engine maintenance.
	// Allow coverage instrumentation of all maintenance passes while retaining
	// a finite bound that catches lock cycles across the concurrent workers.
	tokio::time::timeout(std::time::Duration::from_secs(60), async {
		let (first, (second, writer)) =
			tokio::join!(semantic::worker::sweep(&fixture.f.store), async {
				let blocked_query = Query::select()
					.column(Alias::new("pid"))
					.from(Alias::new("pg_stat_activity"))
					.and_where(Expr::value(barrier_pid).eq(SimpleExpr::FunctionCall(
						Alias::new("ANY").into_iden(),
						vec![SimpleExpr::FunctionCall(
							Alias::new("pg_blocking_pids").into_iden(),
							vec![Expr::col("pid").into()],
						)],
					)))
					.to_string(PostgresQueryBuilder);
				let blocked = tokio::time::timeout(std::time::Duration::from_secs(10), async {
					loop {
						if sqlx::query(&blocked_query)
							.fetch_optional(fixture.f.store.pool.fixture_driver())
							.await
							.unwrap()
							.is_some()
						{
							break;
						}
						tokio::time::sleep(std::time::Duration::from_millis(10)).await;
					}
				})
				.await;
				let mut maintenance = fixture
					.f
					.store
					.pool
					.begin(&aidash_application::tenancy::TEST_FIXTURE)
					.await
					.unwrap();
				let writer = aidash_server::database::lock_order::query_one(
					&mut *maintenance,
					aidash_server::database::lock_order::LockResource::Threads,
					vec![aidash_server::database::lock_order::LockKey::Uuid(
						fixture.thread,
					)],
					aidash_server::database::lock_order::LockMode::Update,
					Some(aidash_server::database::lock_order::NonBlocking::Nowait),
					Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("threads"))
						.and_where(Expr::col("id").eq(Expr::value(fixture.thread)))
						.to_owned(),
				)
				.await;
				maintenance.rollback().await.unwrap();
				budget_barrier.rollback().await.unwrap();
				blocked.expect("indexing must reach the independent durable reservation");
				(semantic::worker::sweep(&fixture.f.store).await, writer)
			});
		first.unwrap();
		second.unwrap();
		assert!(
			matches!(&writer, Err(error) if error.has_database_code("55P03")),
			"maintenance must not acquire the thread writer while indexing reserves its charge"
		);
	})
	.await
	.expect("concurrent indexers must not deadlock the durable reservation");
	assert_eq!(fixture.embeddings.load(Ordering::SeqCst), 3);
	let reported: Option<i64> = {
		let query_bind_1 = entry;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("reported_tokens")),
				))
				.from(reinhardt::query::Alias::new("generation_embedding_usage"))
				.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
					"(purpose = 'index' AND entry_id = ?)".to_owned(),
					vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(fixture.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(reported, None);
	// The sweep also derives one observation. Its successful model call
	// reports two tokens even though the index call reported none.
	assert_eq!(fixture.derivations.load(Ordering::SeqCst), 1);
	assert_eq!(
		fixture.usage().await["used_tokens"],
		before["used_tokens"].as_i64().unwrap() + 2
	);
	fixture.response_mode.store(0, Ordering::SeqCst);
	{
		let query_bind_1 = entry;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("semantic_entries"))
				.value_expr(
					reinhardt::query::Alias::new("next_attempt"),
					reinhardt::query::Expr::cust("CLOCK_TIMESTAMP()"),
				)
				.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(fixture.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let recovered = fixture.f.store.isolated_pool().await.unwrap();
	semantic::worker::sweep(&recovered).await.unwrap();
	recovered.pool.close().await;
	recovered.control_pool.close().await;
	let (state, attempts): (String, i32) = {
		let query_bind_1 = entry;
		sqlx::query_as(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("state")),
				))
				.expr(reinhardt::query::SimpleExpr::from(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("attempts")),
				))
				.from(reinhardt::query::Alias::new("semantic_entries"))
				.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(fixture.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!((state.as_str(), attempts), ("ERROR", 2));
	assert_eq!(
		fixture.embeddings.load(Ordering::SeqCst),
		3,
		"an uncertain failed attempt consumes the remaining call allowance"
	);
	assert_eq!(fixture.usage().await["embedding_calls"], 2);
	fixture.dispose().await;
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn background_indexing_uses_generated_authority_and_checks_expiry_before_http(
	#[case] expired: bool,
	#[future]
	#[from(semantic_fixture)]
	#[with(Some(2), Some(2), false, false)]
	semantic_fixture_1: Fixture,
) {
	let stage = std::cell::Cell::new("fixture setup");
	// Include setup, timeout diagnostics and cleanup in the fixture bound;
	// the narrower remember/index bounds cannot cover those database waits.
	tokio::time::timeout(std::time::Duration::from_secs(180), async {
		let fixture = Box::pin(semantic_fixture_1).await;
		stage.set("remember source");
		let entry = fixture.remember().await;
		let before = fixture.usage().await;
		assert_eq!(before["embedding_calls"], 1);
		stage.set("expire authority");
		if expired {
			sqlx::query(
				&reinhardt::query::Query::update()
					.table(reinhardt::query::Alias::new("generation_requests"))
					.value_expr(
						reinhardt::query::Alias::new("expires_at"),
						reinhardt::query::Expr::cust("CLOCK_TIMESTAMP() - INTERVAL '1 SECOND'"),
					)
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.execute(fixture.f.store.pool.fixture_driver())
			.await
			.unwrap();
		}
		stage.set("index sweep");
		tokio::time::timeout(
			// Native origin checks also run against the real database under coverage.
			// A self-held source lock still cannot settle within this bounded wait.
			std::time::Duration::from_secs(30),
			semantic::worker::sweep(&fixture.f.store),
		)
		.await
		.expect("indexing must not block on a source held by its own authority lease")
		.unwrap();
		stage.set("check indexed state and usage");
		let state: String = {
			let query_bind_1 = entry;
			sqlx::query_scalar(
				&reinhardt::query::Query::select()
					.expr(reinhardt::query::SimpleExpr::from(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("state")),
					))
					.from(reinhardt::query::Alias::new("semantic_entries"))
					.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.fetch_one(fixture.f.store.pool.fixture_driver())
			.await
		}
		.unwrap();
		assert_eq!(state, if expired { "ERROR" } else { "READY" });
		assert_eq!(
			fixture.embeddings.load(Ordering::SeqCst),
			if expired { 2 } else { 3 }
		);
		assert_eq!(
			fixture.usage().await["embedding_calls"],
			if expired { 1 } else { 2 }
		);
		assert_eq!(
			fixture.derivations.load(Ordering::SeqCst),
			usize::from(!expired)
		);
		assert_eq!(
			fixture.usage().await["used_tokens"],
			before["used_tokens"].as_i64().unwrap() + if expired { 0 } else { 4 },
			"indexing and observation each report two tokens under live authority"
		);
		stage.set("fixture cleanup");
		fixture.dispose().await;
	})
	.await
	.unwrap_or_else(|_| {
		panic!(
			"background indexing expired={expired} did not finish within 180s at {}",
			stage.get()
		)
	});
}

#[rstest::rstest]
#[case("unapproved")]
#[case("approved")]
#[tokio::test]
async fn nested_embeddings_intersect_pinned_providers_and_charge_each_ancestor(
	#[case] case: &str,
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(Some(1), Some(2), false, false)]
	semantic_fixture_1: Fixture,
) {
	let approved = case == "approved";
	let mut fixture = semantic_fixture_1;
	let parent = fixture.job.clone();
	let parent_run = fixture.generated_run().await;
	fixture
		.f
		.store
		.control(
			&TEST_FIXTURE,
			parent_run.id,
			aidash_server::domain::RunControlAction::Pause,
		)
		.await
		.unwrap();
	if case == "unapproved" {
		let (_, policies) = common::get(
			&fixture.app,
			&fixture.token,
			"/api/generation/acme/policies",
		)
		.await;
		let mut spec = policies[0]["spec"].clone();
		spec["embedding"] = Value::Null;
		assert_eq!(
			common::post(
				&fixture.app,
				&fixture.token,
				"/api/generation/acme/policies/semantic",
				json!({"expected_revision":1,"spec":spec})
			)
			.await
			.0,
			200
		);
	}
	let (status, task) = common::post(&fixture.app, &fixture.token, &format!("/api/threads/{}/tasks", fixture.thread), json!({"title":"Child specialist","description":"Inherited embedding budget","parent_id":parent_run.task_id,"requirements":{"capability":"semantic.research"}})).await;
	assert_eq!(status, 200);
	let task: Uuid = task["id"].as_str().unwrap().parse().unwrap();
	// This is the trusted origin produced by task_create, whose worker
	// transport is tested in generation.rs. Exercise the budget intersection.
	let chain = vec![
		"alice".to_owned(),
		aidash_server::domain::qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(
				fixture.f.config.deployment.as_str(),
				"acme",
			),
			&parent_run.agent_id,
			&parent_run.agent_version,
		),
	];
	{
		let query_bind_1 = task;
		let query_bind_2 = parent_run.id;
		let query_bind_3 = chain;
		sqlx::query(
			&reinhardt::query::Query::insert()
				.into_table(reinhardt::query::Alias::new("authorization_task_origins"))
				.columns([
					reinhardt::query::Alias::new("task_id"),
					reinhardt::query::Alias::new("source_run_id"),
					reinhardt::query::Alias::new("tenant"),
					reinhardt::query::Alias::new("root_subject"),
					reinhardt::query::Alias::new("subject_chain"),
				])
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(reinhardt::query::SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![reinhardt::query::Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(reinhardt::query::SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![reinhardt::query::Expr::value(query_bind_2.to_owned()).into()],
						))
						.expr(reinhardt::query::Expr::cust("'acme'"))
						.expr(reinhardt::query::Expr::cust("'alice'"))
						.expr(reinhardt::query::SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![reinhardt::query::SimpleExpr::CustomWithExpr(
								format!(
									"ARRAY[{}]::text[]",
									std::iter::repeat_n("?", query_bind_3.len())
										.collect::<Vec<_>>()
										.join(",")
								),
								query_bind_3
									.iter()
									.map(|value| {
										reinhardt::query::Expr::value(value.clone()).into()
									})
									.collect(),
							)],
						))
						.to_owned(),
				)
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(fixture.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let (status, child) = common::post(
		&fixture.app,
		&fixture.token,
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"semantic","reason":"nested work"}),
	)
	.await;
	assert_eq!(status, 200, "{child}");
	fixture.job = child["generation"].clone();
	aidash_server::generation::provision::reconcile(&fixture.f)
		.await
		.unwrap();
	fixture.drive_with_new_queries().await;
	assert_eq!(
		fixture.embeddings.load(Ordering::SeqCst),
		1 + usize::from(approved)
	);
	assert_eq!(
		fixture.inference.load(Ordering::SeqCst),
		usize::from(approved)
	);
	assert_eq!(
		fixture.usage().await["embedding_calls"],
		i64::from(approved)
	);
	assert_eq!(
		fixture.usage().await["used_tokens"],
		if approved { 14 } else { 0 }
	);
	fixture.job = parent;
	assert_eq!(
		fixture.usage().await["embedding_calls"],
		i64::from(approved)
	);
	assert_eq!(
		fixture.usage().await["used_tokens"],
		if approved { 14 } else { 0 }
	);
	fixture.dispose().await;
}

#[rstest::fixture]
fn uncertain_embedding(
	#[from(semantic_fixture)]
	#[with(Some(2), Some(2), false, false)]
	scenario: SemanticFuture,
) -> SemanticFuture {
	async move {
		let scenario = scenario.await;
		scenario.response_mode.store(2, Ordering::SeqCst);
		scenario.advance_query.store(true, Ordering::SeqCst);
		scenario
	}
	.boxed()
	.shared()
}
#[rstest::fixture]
fn embedding_worker_configuration(
	uncertain_embedding: SemanticFuture,
) -> worker_process::ConfigurationFuture {
	async move {
		let fixture = uncertain_embedding.await;
		(
			fixture.f,
			fixture.url,
			fixture.schema,
			Some(fixture.memory_recovery_directory.path().to_owned()),
		)
	}
	.boxed()
	.shared()
}

#[rstest::rstest]
#[tokio::test]
async fn killed_embedding_worker_retains_uncertain_usage_and_restart_reserves_a_new_attempt(
	uncertain_embedding: SemanticFuture,
	#[from(embedding_worker_configuration)]
	#[with(uncertain_embedding.clone())]
	_configuration: worker_process::ConfigurationFuture,
	#[future(awt)]
	#[from(worker_process::worker_process)]
	#[with(_configuration.clone())]
	initial_worker: WorkerProcess,
	#[future(awt)]
	#[from(worker_process::worker_command)]
	#[with(_configuration.clone())]
	restart: worker_process::WorkerCommand,
) {
	let fixture = uncertain_embedding.await;
	let mut worker = initial_worker;
	let reached = tokio::time::timeout(
		std::time::Duration::from_secs(90),
		fixture.embedding_started.notified(),
	)
	.await;
	let states = fixture.f.store.runs(&TEST_FIXTURE).await.unwrap();
	// Background workers attached to this database report NULL columns.
	type ActivityRow = (
		Option<String>,
		Option<String>,
		Option<String>,
		Option<String>,
	);
	let activity: Vec<ActivityRow> = sqlx::query_as(
		&reinhardt::query::Query::select()
			.columns(
				["state", "wait_event_type", "wait_event", "application_name"]
					.map(reinhardt::query::Alias::new),
			)
			.from(reinhardt::query::Alias::new("pg_stat_activity"))
			.and_where(
				reinhardt::query::Expr::col("datname")
					.eq(reinhardt::query::Expr::cust("CURRENT_DATABASE()")),
			)
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_all(fixture.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(
		reached.is_ok(),
		"embedding provider not reached; worker status {:?}; phases={:?}; database activity={activity:?}; log={}",
		worker.process.try_wait(),
		states
			.iter()
			.map(|run| (run.phase().as_str(), run.step))
			.collect::<Vec<_>>(),
		worker.log()
	);
	drop(worker); // Real SIGKILL, before the provider returns usage or a vector.
	assert_eq!(fixture.usage().await["used_tokens"], 0);
	assert_eq!(fixture.usage().await["embedding_calls"], 1);
	fixture.response_mode.store(0, Ordering::SeqCst);
	sqlx::query(
		&reinhardt::query::Query::update()
			.table(reinhardt::query::Alias::new("run_leases"))
			.value_expr(
				reinhardt::query::Alias::new("until"),
				reinhardt::query::Expr::cust("CLOCK_TIMESTAMP() - INTERVAL '1 SECOND'"),
			)
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.execute(fixture.f.store.pool.fixture_driver())
	.await
	.unwrap();
	// Restart after the killed provider call is the behavior under test.
	let worker = WorkerProcess::spawn(restart);
	// Recovery repeats native retrieval and durable reservation boundaries.
	tokio::time::timeout(std::time::Duration::from_secs(90), async {
		let mut sent = false;
		loop {
			let run = fixture.generated_run().await;
			if waiting_for_query_input(&run) && !sent {
				fixture.send_query_input(run.id, 1).await;
				sent = true;
			}
			if run.phase().as_str() == "FAILED" {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("new worker must recover the original run and enforce the retained call limit");
	drop(worker);
	// Recovery resumes the generated Run instead of starting another.
	let generated = fixture.job["agent_id"].as_str().unwrap();
	assert_eq!(
		fixture
			.f
			.store
			.runs(&TEST_FIXTURE)
			.await
			.unwrap()
			.iter()
			.filter(|run| run.agent_id == generated)
			.count(),
		1
	);
	assert_eq!(fixture.embeddings.load(Ordering::SeqCst), 3);
	assert_eq!(fixture.inference.load(Ordering::SeqCst), 1);
	assert_eq!(fixture.usage().await["embedding_calls"], 2);
	assert_eq!(fixture.usage().await["used_tokens"], 14);
	let attempts: (i64, i64) = sqlx::query_as(
		&reinhardt::query::Query::select()
			.expr(reinhardt::query::Expr::cust("COUNT(*)"))
			.expr(reinhardt::query::Expr::cust("COUNT(reported_tokens)"))
			.from(reinhardt::query::Alias::new("generation_embedding_usage"))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_one(fixture.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(attempts, (2, 1));
	fixture.dispose().await;
}

use reinhardt::query::QueryStatementBuilder as _;

#[rstest::rstest]
#[case("current")]
#[case("expired")]
#[case("expires_during_call")]
#[case("truncated")]
#[tokio::test]
async fn native_maintenance_retains_generated_origin_budgets_and_rechecks_expiry(
	#[case] mode: &str,
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(Some(4), Some(2), true, false)]
	semantic_fixture_1: Fixture,
) {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};

	let fixture = semantic_fixture_1;
	let _source = fixture.remember().await;
	if mode == "expires_during_call" {
		fixture.response_mode.store(3, Ordering::SeqCst);
	} else if mode == "truncated" {
		fixture.response_mode.store(4, Ordering::SeqCst);
	}
	let before = fixture.usage().await["used_tokens"].as_i64().unwrap();
	if mode == "expired" {
		sqlx::query(
			&Query::update()
				.table(Alias::new("generation_requests"))
				.value(
					Alias::new("expires_at"),
					chrono::Utc::now() - chrono::Duration::seconds(1),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(fixture.f.store.pool.fixture_driver())
		.await
		.unwrap();
	}
	tokio::time::timeout(
		std::time::Duration::from_secs(10),
		semantic::worker::sweep(&fixture.f.store),
	)
	.await
	.expect("maintenance must not deadlock its origin authority")
	.unwrap();
	assert_eq!(
		fixture.derivations.load(Ordering::SeqCst),
		usize::from(matches!(
			mode,
			"current" | "expires_during_call" | "truncated"
		)),
		"{mode}"
	);
	let state: String = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("state"))
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("kind").eq("observation"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(fixture.f.store.pool.fixture_driver())
	.await
	.unwrap();
	if mode == "current" {
		assert_eq!(state, "complete");
		let after = fixture.usage().await["used_tokens"].as_i64().unwrap();
		assert_eq!(
			after,
			before + 4,
			"source embedding and derivation each settle two reported tokens"
		);
		semantic::worker::sweep(&fixture.f.store).await.unwrap();
		assert_eq!(
			fixture.derivations.load(Ordering::SeqCst),
			1,
			"completed work is idempotent"
		);
	} else if mode == "truncated" {
		let after = fixture.usage().await["used_tokens"].as_i64().unwrap();
		assert_eq!(
			after,
			before + 4,
			"a truncated derivation still reports two tokens alongside the embedding"
		);
		assert_ne!(state, "complete");
	} else {
		assert!(
			matches!(state.as_str(), "blocked" | "failed"),
			"{mode}: {state}"
		);
	}
	fixture.dispose().await;
}

#[rstest::rstest]
#[case("current")]
#[case("expired")]
#[tokio::test]
async fn shared_journal_fact_preserves_origins_and_nested_index_charges(
	#[case] mode: &str,
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(Some(8), Some(2), false, true)]
	semantic_fixture_1: Fixture,
) {
	use aidash_domain::{memory::Bank, registry::EntityRef};

	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};

	// Indexing and observation generation share a maintenance sweep. Keep
	// the independent observation jobs pending to isolate index charges.
	async fn defer_observations(fixture: &Fixture) {
		sqlx::query(
			&Query::update()
				.table(Alias::new("memory_engine_jobs"))
				.value(
					Alias::new("next_attempt"),
					chrono::Utc::now() + chrono::Duration::hours(1),
				)
				.and_where(Expr::col("kind").eq("observation"))
				.and_where(Expr::col("state").eq("pending"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(fixture.f.store.pool.fixture_driver())
		.await
		.unwrap();
	}
	let mut fixture = semantic_fixture_1;
	let parent_job = fixture.job.clone();
	let first = fixture.remember().await;
	// Isolate the nested author's projection from its parent's pending entry.
	defer_observations(&fixture).await;
	semantic::worker::sweep(&fixture.f.store).await.unwrap();
	let parent = fixture.generated_run().await;
	let parent_request: Uuid = fixture.job["id"].as_str().unwrap().parse().unwrap();
	fixture
		.f
		.store
		.control(
			&TEST_FIXTURE,
			parent.id,
			aidash_server::domain::RunControlAction::Pause,
		)
		.await
		.unwrap();
	let (status, task) = common::post(&fixture.app, &fixture.token, &format!("/api/threads/{}/tasks", fixture.thread), json!({"title":"Nested memory author / 入れ子の記憶作成者","description":"Keep origin lineage","parent_id":parent.task_id,"requirements":{"capability":"semantic.research"}})).await;
	assert_eq!(status, 200, "{task}");
	let task: Uuid = task["id"].as_str().unwrap().parse().unwrap();
	let chain = [
		"alice".to_owned(),
		aidash_server::domain::qualified_agent(
			&aidash_domain::nodes::NodeAddress::derived(
				fixture.f.store.deployment.as_str(),
				"acme",
			),
			&parent.agent_id,
			&parent.agent_version,
		),
	];
	// Trusted task_create origin; its worker transport has separate coverage.
	sqlx::query(
		&Query::insert()
			.into_table(Alias::new("authorization_task_origins"))
			.columns(
				[
					"task_id",
					"source_run_id",
					"tenant",
					"root_subject",
					"subject_chain",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(task))
					.expr(Expr::value(parent.id))
					.expr(Expr::value("acme"))
					.expr(Expr::value("alice"))
					.expr(reinhardt::query::SimpleExpr::CustomWithExpr(
						"ARRAY[?,?]::text[]".into(),
						chain
							.iter()
							.cloned()
							.map(|value| Expr::value(value).into())
							.collect(),
					))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(fixture.f.store.pool.fixture_driver())
	.await
	.unwrap();
	let (status, child) = common::post(
		&fixture.app,
		&fixture.token,
		&format!("/api/generation/acme/tasks/{task}/assign"),
		json!({"policy_id":"semantic","reason":"nested memory"}),
	)
	.await;
	assert_eq!(status, 200, "{child}");
	fixture.job = child["generation"].clone();
	let child_request: Uuid = fixture.job["id"].as_str().unwrap().parse().unwrap();
	aidash_server::generation::provision::reconcile(&fixture.f)
		.await
		.unwrap();
	let second = fixture.remember_source(2).await;
	let child_run = fixture.generated_run().await;
	assert_ne!(child_run.id, parent.id);
	// ADR 0126 charges the Thread index under the projecting subject.
	// The child wrote this Unit and its delegation includes the parent.
	let pool = fixture.f.store.pool.fixture_driver();
	let budget_query = || {
		Query::select()
			.columns(["request_id", "used_tokens"].map(Alias::new))
			.from(Alias::new("generation_budgets"))
			.order_by(Alias::new("request_id"), reinhardt::query::Order::Asc)
			.to_string(PostgresQueryBuilder)
	};
	if mode == "expired" {
		sqlx::query(
			&Query::update()
				.table(Alias::new("generation_requests"))
				.value(
					Alias::new("expires_at"),
					chrono::Utc::now() - chrono::Duration::seconds(1),
				)
				.and_where(Expr::col("id").eq(Expr::value(child_request)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(fixture.f.store.pool.fixture_driver())
		.await
		.unwrap();
	}
	let before: Vec<(Uuid, i64)> = sqlx::query_as(&budget_query())
		.fetch_all(fixture.f.store.pool.fixture_driver())
		.await
		.unwrap();
	let calls = fixture.embeddings.load(Ordering::SeqCst);
	defer_observations(&fixture).await;
	semantic::worker::sweep(&fixture.f.store).await.unwrap();
	let after: Vec<(Uuid, i64)> = sqlx::query_as(&budget_query())
		.fetch_all(pool)
		.await
		.unwrap();
	let state: String = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("state"))
			.from(Alias::new("semantic_entries"))
			.and_where(Expr::col("id").eq(Expr::value(second)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pool)
	.await
	.unwrap();
	let mut charged: Vec<(Uuid, Uuid, Option<i64>)> = sqlx::query_as(
		&Query::select()
			.columns(["request_id", "attempt_id", "reported_tokens"].map(Alias::new))
			.from(Alias::new("generation_embedding_usage"))
			.and_where(Expr::col("entry_id").eq(Expr::value(second)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(pool)
	.await
	.unwrap();
	if mode == "current" {
		assert_eq!(state, "READY");
		assert_eq!(fixture.embeddings.load(Ordering::SeqCst), calls + 1);
		assert_eq!(before.len(), 2);
		assert_eq!(after.len(), 2);
		for ((id, before), (after_id, after)) in before.iter().zip(&after) {
			assert_eq!(id, after_id);
			assert_eq!(*after - *before, 2, "the common ancestor is charged once");
		}
		charged.sort_unstable();
		assert_eq!(charged.len(), 2);
		let attempt = charged[0].1;
		let mut expected = vec![
			(parent_request, attempt, Some(2)),
			(child_request, attempt, Some(2)),
		];
		expected.sort_unstable();
		assert_eq!(charged, expected);
	} else {
		assert_eq!(state, "ERROR");
		assert_eq!(fixture.embeddings.load(Ordering::SeqCst), calls);
		assert_eq!(
			before, after,
			"a failed late reservation never partially charges an ancestor"
		);
		assert!(charged.is_empty(), "{charged:?}");
		fixture.dispose().await;
		return;
	}
	// A fact is visible to a different Run only after the author has ended.
	// Finish both authors without replacing their generated delegation chains.
	fixture.remember.store(usize::MAX, Ordering::SeqCst);
	fixture.drive().await;
	assert_eq!(fixture.generated_run().await.phase().as_str(), "COMPLETED");
	fixture.job = parent_job;
	fixture
		.f
		.store
		.control(
			&TEST_FIXTURE,
			parent.id,
			aidash_server::domain::RunControlAction::Resume,
		)
		.await
		.unwrap();
	fixture.drive().await;
	assert_eq!(fixture.generated_run().await.phase().as_str(), "COMPLETED");
	defer_observations(&fixture).await;
	semantic::worker::sweep(&fixture.f.store).await.unwrap();
	let provider = EntityRef {
		id: aidash_domain::registry::bindings::memory_defaults::MEMORY_ID.into(),
		version: aidash_domain::registry::bindings::memory_defaults::VERSION.into(),
	};
	let shared = Bank {
		home: aidash_domain::nodes::NodeAddress::derived(
			fixture.f.store.deployment.as_str(),
			"acme",
		)
		.to_string(),
		tenant: "acme".into(),
		thread: fixture.thread,
		participant: None,
	};
	// A Publication alone cannot prove a Built-in Memory fact. Cite the two
	// original Journal ranges and verify the stored lineage before indexing.
	let mut evidence = vec![];
	for (source, run) in [(first, parent.id), (second, child_run.id)] {
		let recorded: Uuid = sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("run_id"))
				.from(Alias::new("memory_unit_run_origins"))
				.and_where(Expr::col("unit_id").eq(Expr::value(source)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(pool)
		.await
		.unwrap();
		assert_eq!(recorded, run);
		evidence.push(journal_for_run(pool, run).await.unwrap());
	}
	let target = Uuid::now_v7();
	let (status,result)=common::post(&fixture.app,&fixture.token,
        &format!("/api/threads/{}/memory/units/mutate", fixture.thread),
        json!({"operation_id":Uuid::now_v7(),"provider":provider,"bank":shared,"changes":[{"operation":"add","id":target,
        "content":{"kind":"world","learning":"fact","verification":"recorded","text":"Shared vehicle research","entities":[],"evidence":evidence,"links":[]}}]})).await;
	assert_eq!(status, 200, "{result}");
	let mut origins: Vec<Uuid> = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("memory_unit_run_origins"))
			.and_where(Expr::col("unit_id").eq(Expr::value(target)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(pool)
	.await
	.unwrap();
	origins.sort_unstable();
	let mut expected = vec![parent.id, child_run.id];
	expected.sort_unstable();
	assert_eq!(origins, expected);
	// The human projection preserves both Journal origins. It does not
	// spend the generated authors' budgets a second time.
	let before = sqlx::query_as::<_, (Uuid, i64)>(&budget_query())
		.fetch_all(pool)
		.await
		.unwrap();
	defer_observations(&fixture).await;
	semantic::worker::sweep(&fixture.f.store).await.unwrap();
	let projected: String = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("state"))
			.from(Alias::new("semantic_entries"))
			.and_where(Expr::col("id").eq(Expr::value(target)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(projected, "READY");
	assert_eq!(
		before,
		sqlx::query_as::<_, (Uuid, i64)>(&budget_query())
			.fetch_all(pool)
			.await
			.unwrap()
	);
	fixture.dispose().await;
}

#[rstest::rstest]
#[tokio::test]
async fn model_memory_mutations_preserve_existing_human_verification(
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(Some(2), Some(2), false, true)]
	semantic_fixture_1: Fixture,
) {
	use aidash_domain::memory::{Bank, Change, Content, Kind, Learning, Mutation, Verification};
	use aidash_server::{database::native, semantic::native_memory as memory};
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let fixture = semantic_fixture_1;
	let run = fixture.generated_run().await;
	let participant: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("participant_id"))
			.from(Alias::new("memory_run_bindings"))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(fixture.f.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	let bank = Bank {
		home: run.home_node.clone(),
		tenant: "acme".into(),
		thread: run.thread_id,
		participant: Some(participant),
	};
	let evidence: aidash_domain::memory::Evidence = serde_json::from_value(
		journal_for_run(fixture.f.store.pool.fixture_driver(), run.id)
			.await
			.expect("generated Run has Journal evidence"),
	)
	.unwrap();
	let context = aidash_server::tool::ToolContext {
		home: aidash_server::federation::Home::new(fixture.f.clone(), run.clone()),
		store: fixture.f.store.clone(),
		run,
		scope: aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
	};
	let tools = aidash_server::tool::builtins();
	let tool = &tools["memory_mutate"];
	for kind in [Kind::World, Kind::Experience] {
		for verification in [
			Verification::Supported,
			Verification::Contradicted,
			Verification::Unverified,
		] {
			let id = Uuid::now_v7();
			let original = Content {
				text: "Human-reviewed knowledge".into(),
				kind,
				learning: Learning::Fact,
				verification,
				mental_model: None,
				occurred: None,
				entities: vec![],
				evidence: vec![evidence.clone()],
				links: vec![],
			};
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					memory::mutate(
						outside,
						&fixture.f.store,
						&subject_actor(&fixture).await,
						Mutation {
							operation_id: Uuid::now_v7(),
							provider: aidash_server::registry::EntityRef {
								id: aidash_domain::registry::bindings::memory_defaults::MEMORY_ID
									.into(),
								version:
									aidash_domain::registry::bindings::memory_defaults::VERSION
										.into(),
							},
							bank: bank.clone(),
							changes: vec![Change::Add {
								id,
								content: original.clone(),
							}],
						},
					)
					.await
				},
			))
			.await
			.unwrap();
			let mut replacement = original.clone();
			replacement.text = "Model replacement".into();
			replacement.verification = Verification::Unverified;
			let result = aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					tool.invoke(
						outside,
						&context,
						json!({"changes":[Change::Correct { id, expected_revision: 1, content: replacement }]}),
						&format!("correct-{id}"),
					)
					.await
				},
			))
			.await;
			if verification == Verification::Unverified {
				let reply = result.unwrap();
				assert!(reply.get("error").is_none(), "{reply}");
			} else {
				assert_eq!(
					result.unwrap(),
					aidash_domain::tool::KnowledgeRefusal::MemoryUnavailable
						.receipt(aidash_domain::tool::Settlement::Rejected)
				);
			}
			let expected_revision = if verification == Verification::Unverified {
				2
			} else {
				1
			};
			let result = aidash_server::database::run_owner(aidash_server::database::run_root(
				async |outside| {
					tool.invoke(
						outside,
						&context,
						json!({"changes":[Change::Delete { id, expected_revision }]}),
						&format!("delete-{id}"),
					)
					.await
				},
			))
			.await;
			if verification == Verification::Unverified {
				let reply = result.unwrap();
				assert!(reply.get("error").is_none(), "{reply}");
			} else {
				assert_eq!(
					result.unwrap(),
					aidash_domain::tool::KnowledgeRefusal::MemoryUnavailable
						.receipt(aidash_domain::tool::Settlement::Rejected)
				);
			}
			let row = native::query(
				&Query::select()
					.columns(["revision", "deleted", "verification", "text"].map(Alias::new))
					.from(Alias::new("memory_units"))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(fixture.f.store.pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap();
			assert_eq!(
				row.try_get::<bool>("deleted").unwrap(),
				verification == Verification::Unverified
			);
			if verification != Verification::Unverified {
				assert_eq!(row.try_get::<i64>("revision").unwrap(), 1);
				assert_eq!(row.try_get::<String>("text").unwrap(), original.text);
				assert_eq!(
					row.try_get::<String>("verification").unwrap(),
					serde_json::to_value(verification)
						.unwrap()
						.as_str()
						.unwrap()
				);
			}
		}
	}
	fixture.dispose().await;
}

#[rstest::rstest]
#[tokio::test]
async fn completed_learning_origin_remains_live_through_failed_index_retry(
	#[future(awt)]
	#[from(semantic_fixture)]
	#[with(Some(8), Some(2), false, true)]
	semantic_fixture_1: Fixture,
) {
	use aidash_server::database::native;
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let fixture = semantic_fixture_1;
	let entry = fixture.remember().await;
	semantic::worker::sweep(&fixture.f.store).await.unwrap();
	fixture.remember.store(usize::MAX, Ordering::SeqCst);
	fixture.drive().await;
	let run = fixture.generated_run().await;
	assert_eq!(run.phase().as_str(), "COMPLETED");
	// Reindex an admitted generated unit after its Run completes, then fail one
	// provider attempt. Completion must preserve the scheduled retry's authority.
	let metadata: Value = native::query_scalar(
		&Query::select()
			.column(Alias::new("metadata"))
			.from(Alias::new("semantic_entries"))
			.and_where(Expr::col("id").eq(Expr::value(entry)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(fixture.f.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	// Built-in Memory follows the Thread index generation and has no
	// independent embedding role for the provider-specific Reindex action.
	let (code, response) = common::post(
		&fixture.app,
		&fixture.token,
		&format!("/api/threads/{}/semantic/index", fixture.thread),
		json!({"expected_revision":fixture.index["revision"],"spec":thread_index_spec()}),
	)
	.await;
	assert_eq!(code, 200, "{response}");
	fixture.response_mode.store(1, Ordering::SeqCst);
	semantic::worker::sweep(&fixture.f.store).await.unwrap();
	let indexed = || async {
		native::query_scalar::<String>(
			&Query::select()
				.column(Alias::new("state"))
				.from(Alias::new("semantic_entries"))
				.and_where(Expr::col("id").eq(Expr::value(entry)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(fixture.f.store.pool.in_scope(&TEST_FIXTURE))
		.await
	};
	assert_eq!(indexed().await.unwrap(), "ERROR");
	let bank: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("bank_id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").eq(Expr::value(entry)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(fixture.f.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	// Pin an already-completed learning disposition so the test isolates the
	// admitted-unit index retry rather than another model learning invocation.
	let mut tx = fixture.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_engine_jobs"))
			.columns(
				[
					"id",
					"bank_id",
					"provider_id",
					"provider_version",
					"kind",
					"input",
					"authority",
					"state",
					"attempts",
					"next_attempt",
					"created_at",
					"updated_at",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(run.id))
					.expr(Expr::value(bank))
					.expr(Expr::value(
						aidash_domain::registry::bindings::memory_defaults::MEMORY_ID,
					))
					.expr(Expr::value(
						aidash_domain::registry::bindings::memory_defaults::VERSION,
					))
					.expr(Expr::value("learn"))
					.expr(Expr::value(
						json!({"kind":"learn","run":run.id,"revision":run.revision}),
					))
					.expr(Expr::value(json!({"kind":"deployment_administrator"})))
					.expr(Expr::value("complete"))
					.expr(Expr::value(1_i32))
					.expr(Expr::value(chrono::Utc::now()))
					.expr(Expr::value(chrono::Utc::now()))
					.expr(Expr::value(chrono::Utc::now()))
					.expr(Expr::value("acme"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	aidash_server::generation::provision::reconcile(&fixture.f)
		.await
		.unwrap();
	let request_id: Uuid = fixture.job["id"].as_str().unwrap().parse().unwrap();
	let status = || async {
		native::query_scalar::<String>(
			&Query::select()
				.column(Alias::new("status"))
				.from(Alias::new("generation_requests"))
				.and_where(Expr::col("id").eq(Expr::value(request_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(fixture.f.store.pool.in_scope(&TEST_FIXTURE))
		.await
	};
	assert_eq!(
		status().await.unwrap(),
		"ACTIVE",
		"a transient index failure must retain the origin until retry"
	);
	fixture.response_mode.store(0, Ordering::SeqCst);
	let mut tx = fixture.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	// The Thread-wide rebuild also indexed the observation derived from
	// this Unit. Retry all failed entries in this generation together.
	native::query(
		&Query::update()
			.table(Alias::new("semantic_entries"))
			.value(Alias::new("next_attempt"), chrono::Utc::now())
			.and_where(Expr::col("thread_id").eq(Expr::value(fixture.thread)))
			.and_where(Expr::col("state").eq("ERROR"))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	semantic::worker::sweep(&fixture.f.store).await.unwrap();
	assert_eq!(
		indexed().await.unwrap(),
		"READY",
		"the retained origin must authorize the successful retry"
	);
	let bank_identity: aidash_domain::memory::Bank =
		serde_json::from_value(metadata["bank"].clone()).unwrap();
	let provider: aidash_domain::registry::EntityRef =
		serde_json::from_value(metadata["provider"].clone()).unwrap();
	let read = aidash_server::semantic::native_memory::ReadBank {
		bank: bank_identity.clone(),
		provider: provider.clone(),
	};
	let learned =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::semantic::native_memory::list(
				outside,
				&fixture.f.store,
				&subject_actor(&fixture).await,
				read,
			)
			.await
		}))
		.await
		.unwrap();
	let source = learned
		.iter()
		.find(|unit| unit.id == entry)
		.unwrap()
		.clone();
	let mut unrelated = source.content.clone();
	unrelated.text = "Unrelated prior knowledge".into();
	let prior = fixture
		.f
		.store
		.runs(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_iter()
		.find(|other| other.agent_id == "research" && other.thread_id == fixture.thread)
		.unwrap();
	unrelated.evidence = vec![
		serde_json::from_value(
			journal_for_run(fixture.f.store.pool.fixture_driver(), prior.id)
				.await
				.unwrap(),
		)
		.unwrap(),
	];
	unrelated.links.clear();
	let other =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::semantic::native_memory::mutate(
				outside,
				&fixture.f.store,
				&subject_actor(&fixture).await,
				aidash_domain::memory::Mutation {
					operation_id: Uuid::now_v7(),
					provider: provider.clone(),
					bank: bank_identity.clone(),
					changes: vec![aidash_domain::memory::Change::Add {
						id: Uuid::now_v7(),
						content: unrelated,
					}],
				},
			)
			.await
		}))
		.await
		.unwrap()
		.remove(0);
	let mut tx = fixture.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("semantic_entries"))
			.value(Alias::new("state"), "ERROR")
			.and_where(Expr::col("id").eq(Expr::value(other.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	aidash_server::generation::provision::reconcile(&fixture.f)
		.await
		.unwrap();
	assert_eq!(status().await.unwrap(), "COMPLETED");
	// Completion retires the generated Agent's Catalog Approval. A Subject writes
	// a participant bank only while its Agent is approved (a Deployment
	// Administrator once skipped that), so the host re-approves it first.
	let (agent_id, agent_version, approval_revision): (String, String, i64) = sqlx::query_as(
		"SELECT p.agent_id, p.agent_version, c.revision FROM memory_participants p \
		 JOIN authorization_catalog c ON c.tenant = p.tenant AND c.entry_id = p.agent_id \
		 AND c.entry_version = p.agent_version WHERE p.id = $1",
	)
	.bind(bank_identity.participant.expect("a participant bank"))
	.fetch_one(fixture.f.store.pool.fixture_driver())
	.await
	.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: fixture.f.store.pool.clone(),
		}
		.set_catalog(
			outside,
			"acme",
			&aidash_domain::nodes::NodeName::derived("acme"),
			&aidash_server::registry::EntityRef {
				id: agent_id,
				version: agent_version,
			},
			approval_revision,
			true,
			"deployment_administrator",
		)
		.await
	}))
	.await
	.unwrap();
	let (status, deleted) = common::post(
		&fixture.app,
		&fixture.token,
		&format!("/api/threads/{}/memory/units/mutate", fixture.thread),
		json!({"operation_id":Uuid::now_v7(),"provider":provider,"bank":bank_identity,
			"changes":[{"operation":"delete","id":other.id,"expected_revision":other.revision}]}),
	)
	.await;
	assert_eq!(status, 200, "{deleted}");
	let calls = fixture.inference.load(Ordering::SeqCst);
	let operation_id = Uuid::now_v7();
	let mut derived = source.content.clone();
	derived.kind = aidash_domain::memory::Kind::Observation;
	derived.evidence = vec![source.evidence()];
	let (code, response) = common::post(
		&fixture.app,
		&fixture.token,
		&format!("/api/threads/{}/memory/operate", fixture.thread),
		json!({"operation_id":operation_id,"provider":provider,"bank":bank_identity,
            "action":{"action":"derive","kind":"observation","sources":[source.evidence()],
                "mutation":{"operation_id":operation_id,"provider":provider,"bank":bank_identity,
                    "changes":[{"operation":"add","id":Uuid::now_v7(),"content":derived}]}}}),
	)
	.await;
	assert_eq!(
		code, 403,
		"retired source origins must deny model work: {response}"
	);
	assert_eq!(fixture.inference.load(Ordering::SeqCst), calls);
	fixture.dispose().await;
}

#[rstest::fixture]
fn semantic_embeddings() -> Arc<AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn semantic_inference() -> Arc<AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn semantic_response_mode() -> Arc<AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn semantic_remember() -> Arc<AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn semantic_derivations() -> Arc<AtomicUsize> {
	Arc::new(AtomicUsize::new(0))
}

#[rstest::fixture]
fn semantic_embedding_started() -> Arc<tokio::sync::Notify> {
	Arc::new(tokio::sync::Notify::new())
}

#[rstest::fixture]
fn recovery_directory(
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) -> Arc<tempfile::TempDir> {
	Arc::new(directory)
}
#[rstest::fixture]
fn recovery_runtime(
	recovery_directory: Arc<tempfile::TempDir>,
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	async move {
		let mut owner = runtime.await;
		owner.federation.store = aidash_server::database::run_owner(
			aidash_server::database::run_root(async |outside| {
				aidash_server::semantic::services::memory_recovery::initialize(
					outside,
					&owner.federation.store,
					recovery_directory.path().to_owned(),
				)
				.await
			}),
		)
		.await
		.unwrap();
		owner
	}
	.boxed()
	.shared()
}

// The Tenant supplies the embedding. It appears only in the response.
fn thread_index_spec() -> Value {
	json!({"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":true,"max_sources":64,"max_results":10,"max_result_tokens":4096,"max_input_bytes":8192})
}

fn standalone_derivation(request: &Value) -> Option<Value> {
	let content = &request["messages"][1]["content"];
	let text = content.as_str().or_else(|| content[0]["text"].as_str())?;
	serde_json::from_str(text).ok()
}

/// Built-in Memory, which every Agent has and the Node composes without a
/// Registry row (ADR 0126).
fn builtin_memory() -> Value {
	use aidash_domain::registry::bindings::memory_defaults;
	json!({"id":memory_defaults::MEMORY_ID,"version":memory_defaults::VERSION})
}

/// The first Context Journal entry of the generated Run calling the model, as
/// `journal_range` evidence. That Run is the only one neither paused nor
/// terminal: nested scenarios pause the parent before the child remembers, and
/// the Journal provenance Run of the shared fact has completed.
async fn current_journal(pool: &sqlx::PgPool) -> Option<Value> {
	use reinhardt::query::{Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query};
	let run: Option<Uuid> = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("control").eq("ACTIVE"))
			.and_where(Expr::col("phase").ne("COMPLETED"))
			.and_where(Expr::col("phase").ne("FAILED"))
			.and_where(Expr::col("phase").ne("CANCELLED"))
			.order_by(Alias::new("updated_at"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(pool)
	.await
	.unwrap();
	journal_for_run(pool, run?).await
}

async fn journal_for_run(pool: &sqlx::PgPool, run: Uuid) -> Option<Value> {
	use reinhardt::query::{Alias, Expr, Func, PostgresQueryBuilder, Query};
	let seq: Option<i64> = sqlx::query_scalar(
		&Query::select()
			.expr(Func::min(Expr::col("seq").into()))
			.from(Alias::new("run_context_events"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pool)
	.await
	.unwrap();
	seq.map(|seq| json!({"kind":"journal_range","run_id":run,"from_seq":seq,"through_seq":seq}))
}

/// A person's Built-in Memory fact must cite a Context Journal range (ADR 0126:
/// "Each fact names its Run and Context Journal range"). Records a completed Run
/// of the bootstrap Task with one Journal entry, as the Run that learned the
/// fact would have, and returns that range as evidence. The Run never updates
/// again, so it sorts last in `Store::runs` (newest `updated_at` first).
async fn journal_provenance(f: &Federation, task: Uuid, thread: Uuid) -> Value {
	use aidash_domain::run_state::{RecoveryState, RunState, TerminalState};
	use aidash_server::database::native;
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
	let run = Uuid::now_v7();
	let pending = aidash_domain::run_state::encode(
		&RunState::Completed(TerminalState {}),
		&RecoveryState::default(),
	)
	.unwrap();
	let mut row = Query::select();
	for value in [
		Expr::value(run),
		Expr::value(task),
		Expr::value(thread),
		Expr::value(
			aidash_domain::nodes::NodeAddress::derived(f.store.deployment.as_str(), "acme")
				.to_string(),
		),
		Expr::value(aidash_domain::nodes::NodeName::derived("acme").to_string()),
		Expr::value("research"),
		Expr::value("1.0.0"),
		Expr::value("COMPLETED"),
		Expr::value(pending),
		Expr::value(1_i64),
		Expr::value("acme"),
	] {
		row.expr(value);
	}
	let event = json!({"source":"generation semantic fixture"});
	let digest = aidash_domain::registry::rules::digest(&event);
	let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run),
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
						"pending",
						"revision",
						"tenant",
					]
					.map(Alias::new),
				)
				.from_subquery(row);
		},
	)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("run_context_events"))
			.columns(["run_id", "seq", "origin", "event", "digest", "tenant"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(run))
					.expr(Expr::value(1_i64))
					.expr(Expr::value("appended"))
					.expr(Expr::value(event))
					.expr(Expr::value(digest))
					.expr(Expr::value("acme"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	json!({"kind":"journal_range","run_id":run,"from_seq":1,"through_seq":1})
}

#[rstest::fixture]
fn semantic_router(
	#[default(None)] allowance: Option<i64>,
	#[default(None)] usage: Option<u64>,
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[from(semantic_provider_state)] _state: SemanticProviderState,
) -> upstream_fixtures::RouterFuture {
	let SemanticProviderState {
		embeddings,
		inference,
		response_mode,
		remember,
		advance_query,
		derivations,
		embedding_started,
	} = _state;
	async move {let f = runtime.await.federation;
let embedding_calls = embeddings.clone();
		let model_calls = inference.clone();

		let embedding_mode = response_mode.clone();

		let model_mode = remember.clone();
		let query_turns = advance_query.clone();

		let derived_calls = derivations.clone();

		let derivation_mode = response_mode.clone();
		let model_pool = f.store.pool.fixture_driver().clone();

		let started = embedding_started.clone();
		let pool = f.store.pool.fixture_driver().clone();
		let provider = reinhardt::test::stub::StubRouter::new()
.route("/v1/embeddings", http::Method::POST, reply(move |request: reinhardt::Request| {let input = request.json::<Value>().unwrap();
                let calls = embedding_calls.clone();
                let pool = pool.clone();
                let mode = embedding_mode.clone();
                let started = started.clone();
                async move {
                    let before = calls.fetch_add(1, Ordering::SeqCst);
                    if before > 0 && allowance.is_some() && input["input"] != "A car carries passengers." {
                        let attempts: i64 = sqlx::query_scalar(&reinhardt::query::Query::select().expr(reinhardt::query::Expr::cust("COUNT(*)")).from(reinhardt::query::Alias::new("generation_embedding_usage")).to_string(reinhardt::query::PostgresQueryBuilder)).fetch_one(&pool).await.unwrap();
                        assert!(attempts > 0, "the attempt must be durable before HTTP");
                    }
                    if mode.load(Ordering::SeqCst) == 1 {
                        return reinhardt::Response::new(http::StatusCode::SERVICE_UNAVAILABLE);
                    }
                    if mode.load(Ordering::SeqCst) == 2 {
                        started.notify_one();
                        std::future::pending::<()>().await;
                    }
                    reinhardt::Response::ok().with_json(&json!({"model":"fixture-embedding","data":[{"index":0,"embedding":[1.0,0.0,0.0]}],"usage":(if before == 0 { Some(1) } else { usage }).map(|tokens| json!({"prompt_tokens":tokens,"total_tokens":tokens}))})).unwrap()
                }
            }))
.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let input = request.json::<Value>().unwrap();
                let calls = model_calls.clone();
                let remember = model_mode.clone();
                let query_turns = query_turns.clone();
                let derived = derived_calls.clone();
                let mode = derivation_mode.clone();
                let pool = model_pool.clone();
                async move {
                    if let Some(context) = standalone_derivation(&input)
                        && context.get("units").is_some() {
                        use aidash_domain::memory::{Content, Unit, Verification};
                        use reinhardt::query::{Alias, PostgresQueryBuilder, Query, QueryStatementBuilder};

                        derived.fetch_add(1, Ordering::SeqCst);
                        if mode.load(Ordering::SeqCst) == 3 {
                            sqlx::query(&Query::update().table(Alias::new("generation_requests")).value(Alias::new("expires_at"),chrono::Utc::now()-chrono::Duration::seconds(1)).to_string(PostgresQueryBuilder)).execute(&pool).await.unwrap();
                        }

                        if mode.load(Ordering::SeqCst) == 4 {
                            return reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"length","message":{"role":"assistant","content":"Incomplete"}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap();
                        }
                        let units: Vec<Unit> = serde_json::from_value(context["units"].clone()).unwrap();
                        let mut result: Content = units[0].content.clone();
                        result.kind = serde_json::from_value(context["kind"].clone()).unwrap();
                        result.verification = Verification::Unverified;
                        result.evidence = units.iter().map(Unit::evidence).collect();
                        result.text = "Derived generated vehicle findings / 生成された車両の知見".into();
                        return reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":serde_json::to_string(&result).unwrap()}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap();
                    }
                    let turn = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let mode = remember.load(Ordering::SeqCst);
                    if mode == usize::MAX {
                        return reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"Vehicle research complete."}}],"usage":{"prompt_tokens":10,"completion_tokens":2}})).unwrap();
                    }
                    let (name, arguments) = if mode > 0 {
                        let id = remembered_id(mode);
                        // Built-in Memory admits a model's fact only with the calling
                        // Run's Context Journal range (ADR 0126). Observe once more
                        // while that Run has recorded no Journal entry yet.
                        match current_journal(&pool).await {
                            Some(provenance) => ("memory_mutate", serde_json::to_string(&json!({"changes":[{"operation":"add","id":id,"content":{"text":"Generated vehicle findings","kind":"experience","learning":"fact","verification":"recorded","occurred":null,"entities":[],"evidence":[provenance],"links":[]}}]})).unwrap()),
                            None => ("thread_observe", "{}".to_owned()),
                        }
                    } else if query_turns.load(Ordering::SeqCst) {
                        ("task_wait", json!({"seconds":300}).to_string())
                    } else { ("thread_observe", "{}".to_owned()) };
                    reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":format!("observe-{turn}"),"type":"function","function":{"name":name,"arguments":arguments}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":2}})).unwrap()
                }
            })).into_server_router();



Arc::new(provider)}.boxed().shared()
}

type SemanticFuture = Shared<BoxFuture<'static, Fixture>>;
mod semantic_fixture_composition {
	// rstest 0.26.1 does not copy function-level allows onto generated partial_N functions.
	// Keep the distinct scenario inputs and owned infrastructure visible in this fixture graph.
	#![allow(clippy::too_many_arguments)]
	use super::*;
	// `maintenance` still chooses the seed: a plain Thread index entry, or a
	// person's fact in the Thread bank that Built-in Memory recalls.
	// `learning` and `maintenance` no longer change any memory policy: Built-in
	// Memory always learns from Runs and maintains observations (ADR 0126).
	#[rstest::fixture]
	pub(super) fn semantic_fixture(
		#[default(None)] allowance: Option<i64>,
		#[default(None)] _usage: Option<u64>,
		#[default(false)] maintenance: bool,
		#[default(false)] memory_only: bool,
		#[from(semantic_provider_state)] _state: SemanticProviderState,
		recovery_directory: Arc<tempfile::TempDir>,
		#[from(recovery_runtime)]
		#[with(recovery_directory.clone())]
		_runtime: common::RuntimeFuture,
		#[from(semantic_router)]
		#[with(allowance, _usage, _runtime.clone(), _state.clone())]
		_router: upstream_fixtures::RouterFuture,
		#[from(async_upstream)]
		#[with(_router.clone())]
		server: upstream_fixtures::UpstreamFuture,
		#[from(common::native_application)]
		#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router|router), _runtime.clone())]
		application: common::ApplicationFuture,
	) -> SemanticFuture {
		let SemanticProviderState {
			embeddings,
			inference,
			response_mode,
			remember,
			advance_query,
			derivations,
			embedding_started,
		} = _state;
		async move {let application=application.await;let (f,url,schema)=application.runtime.parts();let app=application.application;let server=server.await;let endpoint=server.url.clone();let memory_recovery_directory=recovery_directory;
		let (_, token, original_task) = common::bootstrap_with_context(&f, &app, &endpoint, true).await;
		let thread = f.store.task(&TEST_FIXTURE, original_task).await.unwrap().thread_id;
		let (_, mut template) = common::get(&app, &token, "/api/registry/research/1.0.0")
		.await;
		template.as_object_mut().unwrap().remove("binding_normalization");
		template["id"] = json!("semantic-template");
		template["capabilities"] = json!(["semantic.research"]);
		{
			let (status, response) = common::post(&app, &token, "/api/registry", json!({"id":"embedding","version":"1.0.0","kind":"embedding","name":{"en":"Approved embedding"},"description":{"en":"Local embedding fixture"},"config":{"provider":"openai_compatible","endpoint":format!("{endpoint}/v1"),"model":"fixture-embedding","model_version":"1","dimensions":3}})).await;
			assert_eq!(status, 200, "{response}");
			assert_eq!(
				common::post(&app, &token, "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"embedding","version":"1.0.0"},"expected_revision":0,"enabled":true}))
				.await
				.0,
				200
			);
		}
		// Over HTTP a Thread index takes the Tenant's active embedding (#1123), and
		// Built-in Memory searches by meaning with that index's embedding (ADR 0126,
		// 2026-11-24). Select the approved fixture embedding before any index
		// exists, so the switch is immediate and the index, the memory facts and
		// the Generation Policy below all name this one Registry definition.
		{
			let admin = common::BrowserMapping::new(&f, "acme", "alice").await;
			let (status, selected) = admin
				.send(
					"PUT",
					"/api/tenants/acme/embedding-settings",
					json!({"embedding":{"id":"embedding","version":"1.0.0"},"expected_revision":0,"confirm":true}),
				)
				.await;
			assert_eq!(status, 200, "{selected}");
			assert_eq!(
				selected["settings"]["active"],
				json!({"id":"embedding","version":"1.0.0"}),
				"{selected}"
			);
		}
		// Built-in Memory recalls once per Run. A required Workspace Retrieval
        // Source makes each new query exercise the generated embedding grant.
        template["config"]["bindings"] = if maintenance || memory_only {
            json!([])
        } else {
            let id = "generated-retrieval";
            let (status, body) = common::post(&app,&token,"/api/registry",json!({"id":id,"version":"1.0.0","kind":"source","name":{"en":"Required research context"},"description":{"en":"Workspace query fixture"},"config":{"schema_version":1,"source":{"adapter":"workspace_retrieval","on_unavailable":"pause"}}})).await;
            assert_eq!(status,200,"{body}");
            let (status, body) = common::post(&app,&token,"/api/authorization/acme/catalog",json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":id,"version":"1.0.0"},"expected_revision":0,"enabled":true})).await;
            assert_eq!(status,200,"{body}");
            json!([{"kind":"source","target":{"registry_deployment":f.config.deployment,"id":id,"version":"1.0.0"},"narrow":{}}])
        };
        let spec = json!({"enabled":true,"template":template,"permissions":{"roles":[],"groups":[],"attributes":{}},"approval_required":false,"limits":{"max_agents":2,"max_concurrent":2,"max_depth":2,"lifetime_seconds":3600},"embedding":allowance.map(|calls| json!({"provider":{"id":"embedding","version":"1.0.0"},"calls_per_agent":calls,"call_budget":calls*2}))});
		let (status, response) = common::post(&app, &token, "/api/generation/acme/policies/semantic", json!({"expected_revision":0,"spec":spec}))
		.await;
		assert_eq!(status, 200, "{response}");
		let (status, index) = common::post(&app, &token, &format!("/api/threads/{thread}/semantic/index"), json!({"expected_revision":0,"spec":thread_index_spec()})).await;
		assert_eq!(status, 200, "{index}");
		assert_eq!(
			index["spec"]["embedding"]["model"], "fixture-embedding",
			"the index must take the Tenant's fixture embedding: {index}"
		);

		if !memory_only {
			// Workspace Retrieval selects messages and attachments. Memory entries
			// belong to the bound Memory Provider and cannot fund this query.
			let reference = f.store.message_record(&TEST_FIXTURE, thread, "human",
				"A car carries passengers.", Some("semantic-reference")).await.unwrap();
			assert_eq!(common::post(&app, &token, &format!("/api/threads/{thread}/semantic/entries"), json!({"key":"reference","expected_revision":0,"source":{"kind":"message","id":reference.id},"metadata":{}})).await.0,200);
		} else {
			let bank = json!({"home":aidash_domain::nodes::NodeAddress::derived(f.store.deployment.as_str(),"acme").to_string(),"tenant":"acme","workspace":thread,"participant":null});
			let (status,response)=common::post(&app, &token, &format!("/api/threads/{thread}/memory/operate"), json!({"operation_id":Uuid::now_v7(),"provider":builtin_memory(),"bank":bank,"action":{"action":"configure_bank","expected_revision":0}})).await;
			assert_eq!(status, 200, "{response}");
			// A person's Built-in Memory fact cites the Journal of the Run that learned it.
			let provenance = journal_provenance(&f, original_task, thread).await;
			let (status,response)=common::post(&app, &token, &format!("/api/threads/{thread}/memory/units/mutate"), json!({"operation_id":Uuid::now_v7(),"provider":builtin_memory(),"bank":bank,"changes":[{"operation":"add","id":Uuid::now_v7(),"content":{"text":"A car carries passengers.","kind":"world","learning":"fact","verification":"unverified","occurred":null,"entities":[],"evidence":[provenance],"links":[]}}]})).await;
			assert_eq!(status, 200, "{response}");
		}

		semantic::worker::sweep(&f.store).await.unwrap();
		let projections = aidash_server::database::native::query(
			&reinhardt::query::Query::select()
				.columns(["state", "last_error"].map(reinhardt::query::Alias::new))
				.from(reinhardt::query::Alias::new("semantic_entries"))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_all(f.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		let projections: Vec<_> = projections
			.iter()
			.map(|row| {
				(
					row.try_get::<String>("state").unwrap(),
					row.try_get::<Option<String>>("last_error").unwrap(),
				)
			})
			.collect();
		assert_eq!(
			embeddings.load(Ordering::SeqCst),
			1,
			"initial index status: {projections:?}"
		);
		let (status, task) = common::post(&app, &token, &format!("/api/threads/{thread}/tasks"), json!({"title":"Vehicle research","description":"Use related memory","parent_id":original_task,"requirements":{"capability":"semantic.research"}})).await;
		assert_eq!(status, 200, "{task}");
		let task = Uuid::parse_str(task["id"].as_str().unwrap()).unwrap();
		let (status, assignment) = common::post(&app, &token, &format!("/api/generation/acme/tasks/{task}/assign"), json!({"policy_id":"semantic","reason":"missing specialist"}))
		.await;
		assert_eq!(status, 200, "{assignment}");
		assert_eq!(assignment["kind"], "generated");
		aidash_server::generation::provision::reconcile(&f)
			.await
			.unwrap();
		Harness {
			federation: f.clone(),
		}
		.worker_once()
		.await
		.unwrap();
		Fixture {
			f,
			url,
			schema,
			app,
			token,
			thread,
			index,
			job: assignment["generation"].clone(),
			embeddings,
			inference,
			response_mode,
			remember,
			advance_query,
			derivations,
			embedding_started,
			server,
			memory_recovery_directory,
		}
	}.boxed().shared()
	}
}
use semantic_fixture_composition::semantic_fixture;

#[derive(Clone)]
struct SemanticProviderState {
	embeddings: Arc<AtomicUsize>,
	inference: Arc<AtomicUsize>,
	response_mode: Arc<AtomicUsize>,
	remember: Arc<AtomicUsize>,
	advance_query: Arc<AtomicBool>,
	derivations: Arc<AtomicUsize>,
	embedding_started: Arc<tokio::sync::Notify>,
}
#[rstest::fixture]
fn semantic_provider_state(
	#[from(semantic_embeddings)] embeddings: Arc<AtomicUsize>,
	#[from(semantic_inference)] inference: Arc<AtomicUsize>,
	#[from(semantic_response_mode)] response_mode: Arc<AtomicUsize>,
	#[from(semantic_remember)] remember: Arc<AtomicUsize>,
	#[from(semantic_derivations)] derivations: Arc<AtomicUsize>,
	#[from(semantic_embedding_started)] embedding_started: Arc<tokio::sync::Notify>,
) -> SemanticProviderState {
	SemanticProviderState {
		embeddings,
		inference,
		response_mode,
		remember,
		advance_query: Arc::new(AtomicBool::new(false)),
		derivations,
		embedding_started,
	}
}
