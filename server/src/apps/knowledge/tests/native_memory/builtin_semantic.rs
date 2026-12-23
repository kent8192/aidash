//! Built-in Memory searches by meaning only with its Thread index's embedding (#1123).
use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The fact and the query share no word, so only the embedding can join them:
/// texts about Friday land on one axis, anything else on another.
#[derive(Clone)]
struct BuiltinSemanticState {
	fail_embeddings: Arc<AtomicBool>,
	embedding_calls: Arc<AtomicUsize>,
	reflection_calls: Arc<AtomicUsize>,
	replay_reflection: Arc<AtomicBool>,
	/// Holds the next embedding request until the test releases it.
	hold: Arc<std::sync::Mutex<Option<Hold>>>,
}
#[derive(Clone, Default)]
struct Hold {
	entered: Arc<tokio::sync::Notify>,
	release: Arc<tokio::sync::Notify>,
	/// Hold only a request whose input contains this text.
	only: Option<&'static str>,
}
#[fixture]
fn builtin_semantic_state() -> BuiltinSemanticState {
	BuiltinSemanticState {
		fail_embeddings: Arc::new(AtomicBool::new(false)),
		embedding_calls: Arc::new(AtomicUsize::new(0)),
		reflection_calls: Arc::new(AtomicUsize::new(0)),
		replay_reflection: Arc::new(AtomicBool::new(false)),
		hold: Arc::default(),
	}
}
#[fixture]
fn builtin_semantic_router(
	#[from(builtin_semantic_state)] state: BuiltinSemanticState,
) -> std::sync::Arc<Router> {
	let fail = state.fail_embeddings;
	let calls = state.embedding_calls;
	let hold = state.hold;
	let reflections = state.reflection_calls;
	let replay_reflection = state.replay_reflection;
	std::sync::Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/v1/embeddings",
				http::Method::POST,
				reply(move |request: reinhardt::Request| {
					let input = request.json::<serde_json::Value>().unwrap();
					let fail = fail.clone();
					let calls = calls.clone();
					let text = input["input"].to_string();
					let held = {
						let mut slot = hold.lock().unwrap();
						match slot.as_ref() {
							Some(held) if held.only.is_none_or(|only| text.contains(only)) => {
								slot.take()
							}
							_ => None,
						}
					};
					async move {
						calls.fetch_add(1, Ordering::SeqCst);
						if let Some(held) = held {
							held.entered.notify_one();
							held.release.notified().await;
						}
						if fail.load(Ordering::SeqCst) {
							return reinhardt::Response::new(http::StatusCode::SERVICE_UNAVAILABLE);
						}
						let vector = if text.contains("Friday") || text.contains("金曜") {
							[1.0, 0.0, 0.0]
						} else {
							[0.0, 1.0, 0.0]
						};
						reinhardt::Response::ok()
							.with_json(&json!({"model":input["model"],"data":[{"index":0,"embedding":vector}],"usage":{"prompt_tokens":1,"total_tokens":1}}))
							.unwrap()
					}
				}),
			)
			.route(
				"/v1/chat/completions",
				http::Method::POST,
				reply(move |request: reinhardt::Request| {
					let request = request.json::<serde_json::Value>().unwrap();
					let reflections = reflections.clone();
					let replay = replay_reflection.load(Ordering::SeqCst);
					async move {
						assert_eq!(request["reasoning_effort"], "high");
						let call = reflections.fetch_add(1, Ordering::SeqCst);
						if replay && call == 0 {
							return reinhardt::Response::new(http::StatusCode::SERVICE_UNAVAILABLE);
						}
						let context: serde_json::Value = serde_json::from_str(
							request["messages"][1]["content"].as_str().unwrap(),
						).unwrap();
						let unit = &context["context"][0];
						let step = json!({"step":"answer","reflection":{"text":"The office plants need water.","evidence":[{"kind":"unit","bank":unit["bank"],"id":unit["id"],"revision":unit["revision"]}]}});
						reinhardt::Response::ok()
							.with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":step.to_string()}}],"usage":{"prompt_tokens":10,"completion_tokens":5}}))
							.unwrap()
					}
				}),
			)
			.into_server_router(),
	)
}
pub(super) struct BuiltinSemanticProvider {
	state: BuiltinSemanticState,
	pub(super) server: reinhardt::test::fixtures::server::TestServerGuard,
}
#[fixture]
pub(super) async fn builtin_semantic_provider(
	#[from(builtin_semantic_state)] state: BuiltinSemanticState,
	#[from(builtin_semantic_router)]
	#[with(state.clone())]
	_router: std::sync::Arc<Router>,
	#[future(awt)]
	#[from(upstream::upstream)]
	#[with(_router.clone())]
	server: reinhardt::test::fixtures::server::TestServerGuard,
) -> BuiltinSemanticProvider {
	BuiltinSemanticProvider { state, server }
}

fn index_change(
	endpoint: &str,
	expected_revision: i64,
	enabled: bool,
	acknowledge_memory_embeddings: bool,
) -> aidash_server::semantic::ConfigureIndex {
	aidash_server::semantic::ConfigureIndex {
		expected_revision,
		acknowledge_memory_embeddings,
		spec: aidash_server::semantic::IndexSpec {
			embedding: serde_json::from_value(json!({"provider":"openai_compatible","endpoint":endpoint,"model":"fixture","model_version":"1.0.0","dimensions":3})).unwrap(),
			vector: aidash_domain::semantic::VectorConfig {
				provider: "postgres".into(),
				endpoint: "local".into(),
				credential_env: None,
			},
			enabled,
			auto_context: false,
			max_sources: 64,
			max_results: 4,
			max_result_tokens: 8192,
			max_input_bytes: 16384,
			max_image_bytes: 8 * 1024 * 1024,
			max_images: 256,
		},
	}
}

pub(super) async fn projection_state(store: &Store, id: Uuid) -> Option<String> {
	aidash_server::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("state"))
			.from(Alias::new("semantic_entries"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap()
}

fn recall_operation(bank: &Bank, text: &str) -> memory::Operation {
	memory::Operation {
		operation_id: Uuid::now_v7(),
		provider: reference("aidash.memory"),
		bank: bank.clone(),
		action: memory::Action::Recall {
			query: RecallQuery {
				text: text.into(),
				time: None,
				kinds: vec![],
				max_tokens: 8192,
			},
		},
	}
}

async fn recall(store: &Store, bank: &Bank, text: &str) -> Recall {
	let operation = recall_operation(bank, text);
	match memory::operate(store, &administrator(store).await, operation)
		.await
		.unwrap()
	{
		memory::Outcome::Recall(recall) => recall,
		other => panic!("unexpected memory outcome: {other:?}"),
	}
}

#[rstest]
#[tokio::test]
async fn builtin_memory_uses_thread_index_embedding(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[future(awt)]
	#[from(builtin_semantic_provider)]
	fixture: BuiltinSemanticProvider,
) {
	let endpoint = format!("{}/v1", fixture.server.url);
	let database = database.await;
	let (store, registry, thread) = setup_endpoint(&database, bounds, &endpoint).await;
	let (proof, recorder) = super::review_lifecycle::journal_proof_with_bank(&store, thread).await;
	let actor = administrator(&store).await;
	let bank = Bank {
		home: aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
			.to_string(),
		tenant: "acme".into(),
		thread,
		participant: None,
	};
	memory::operate(
		&store,
		&actor,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider: reference("aidash.memory"),
			bank: bank.clone(),
			action: memory::Action::ConfigureBank {
				expected_revision: 0,
			},
		},
	)
	.await
	.unwrap();

	let friday = Uuid::now_v7();
	let plants = Uuid::now_v7();
	for (id, text) in [
		(friday, "Releases are frozen on Fridays."),
		(plants, "The office plants need water."),
	] {
		memory::mutate(
			&store,
			&actor,
			Mutation {
				provider: reference("aidash.memory"),
				..mutation(
					&bank,
					Change::Add {
						id,
						content: Content {
							evidence: vec![proof.clone()],
							..content(text)
						},
					},
				)
			},
		)
		.await
		.unwrap();
		assert_eq!(
			projection_state(&store, id).await.as_deref(),
			Some("PENDING")
		);
	}
	// A fact not yet embedded is left to keyword search, which shares no word.
	let question = "金曜日にデプロイしてもいい?";
	assert_eq!(recall(&store, &bank, question).await, Recall::Empty);

	// Facts admitted before the index existed have no projection; configuring
	// the index embeds them.
	aidash_server::database::native::query(
		&Query::delete()
			.from_table(Alias::new("semantic_points"))
			.and_where(Expr::col("entry_id").is_in([Expr::value(friday), Expr::value(plants)]))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	aidash_server::database::native::query(
		&Query::delete()
			.from_table(Alias::new("semantic_entries"))
			.and_where(Expr::col("id").is_in([Expr::value(friday), Expr::value(plants)]))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(projection_state(&store, friday).await, None);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::semantic::service::configure(
			outside,
			&store,
			&actor,
			thread,
			index_change(&endpoint, 1, true, false),
		)
		.await
	}))
	.await
	.unwrap();
	assert!(projection_state(&store, friday).await.is_some());
	let budget = Uuid::now_v7();
	let db = store.pool.fixture_driver();
	sqlx::query("INSERT INTO budgets (id, tenant, scope_kind, scope_key, period, hard_limit_nanocredits, on_hard_limit, recipients, revision, created_at, created_by, updated_at) VALUES ($1, 'acme', 'tenant', '', 'monthly', 1, 'stop', '{}', 1, now(), 'alice', now())")
		.bind(budget)
		.execute(db)
		.await
		.unwrap();
	sqlx::query("INSERT INTO budget_spend (tenant, day, node, root_subject, duty_id, spent_nanocredits, unpriced_calls) VALUES ('acme', date_trunc('day', now(), 'UTC'), 'elsewhere', '', '00000000-0000-0000-0000-000000000000', 1, 0)")
		.execute(db)
		.await
		.unwrap();
	aidash_server::semantic::worker::sweep(&store)
		.await
		.unwrap();
	assert_eq!(fixture.state.embedding_calls.load(Ordering::SeqCst), 0);
	assert_eq!(
		projection_state(&store, friday).await.as_deref(),
		Some("ERROR")
	);
	sqlx::query("UPDATE budgets SET hard_limit_nanocredits = 1000000000 WHERE id = $1")
		.bind(budget)
		.execute(db)
		.await
		.unwrap();
	sqlx::query("UPDATE semantic_entries SET next_attempt = now() WHERE id IN ($1, $2)")
		.bind(friday)
		.bind(plants)
		.execute(db)
		.await
		.unwrap();
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		loop {
			aidash_server::semantic::worker::sweep(&store)
				.await
				.unwrap();
			let mut ready = true;
			for id in [friday, plants] {
				let state = projection_state(&store, id).await;
				if state.as_deref() == Some("ERROR") {
					let error: Option<String> = aidash_server::database::native::query_scalar(
						&Query::select()
							.column(Alias::new("last_error"))
							.from(Alias::new("semantic_entries"))
							.and_where(Expr::col("id").eq(Expr::value(id)))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
					.await
					.unwrap();
					panic!("built-in indexing failed: {error:?}");
				}
				ready &= state.as_deref() == Some("READY");
			}
			if ready {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("built-in facts must be embedded once the index is enabled");
	let unpriced: i64 = sqlx::query_scalar(
		"SELECT unpriced_calls FROM budget_spend WHERE tenant = 'acme' AND node = $1 AND root_subject = '' AND duty_id = '00000000-0000-0000-0000-000000000000'",
	)
	.bind(aidash_domain::nodes::NodeName::derived("acme").to_string())
	.fetch_one(db)
	.await
	.unwrap();
	assert_eq!(unpriced, 2);
	let Recall::Ready { units } = recall(&store, &bank, question).await else {
		panic!("the Friday fact must be found by meaning");
	};
	assert_eq!(units[0].id, friday, "the closest fact ranks first");

	// An embedding outage leaves keyword search instead of failing the recall.
	fixture.state.fail_embeddings.store(true, Ordering::SeqCst);
	let before = fixture.state.embedding_calls.load(Ordering::SeqCst);
	let Recall::Ready { units } = recall(&store, &bank, "Releases").await else {
		panic!("the Friday fact must be found by keyword during the outage");
	};
	assert_eq!(units[0].id, friday);
	assert_eq!(
		fixture.state.embedding_calls.load(Ordering::SeqCst),
		before + 1
	);
	fixture.state.fail_embeddings.store(false, Ordering::SeqCst);

	// The optional embedding must fall back before any I/O at ledger capacity.
	let config = builtin_config();
	let cap = config["policy"]["retention"]["max_model_operations"]
		.as_i64()
		.unwrap();
	sqlx::query(
		"INSERT INTO memory_model_operations (id, bank_id, provider_id, provider_version, digest, calls, tokens, cost_micros, created_at, tenant)
		 SELECT gen_random_uuid(), b.id, 'aidash.memory', '1.0.0', 'capacity fixture', 0, 0, 0, now(), b.tenant
		 FROM memory_banks b CROSS JOIN generate_series(1, $2::bigint)
		 WHERE b.thread_id = $1 AND b.participant_id IS NULL
		 LIMIT $2 - (SELECT count(*) FROM memory_model_operations m JOIN memory_banks b ON m.bank_id = b.id
		 WHERE b.thread_id = $1 AND b.participant_id IS NULL)",
	)
	.bind(thread)
	.bind(cap)
	.execute(db)
	.await
	.unwrap();
	let before = fixture.state.embedding_calls.load(Ordering::SeqCst);
	let Recall::Ready { units } = recall(&store, &bank, "Releases").await else {
		panic!("the Friday fact must be found by keyword at ledger capacity");
	};
	assert_eq!(units[0].id, friday);
	assert_eq!(fixture.state.embedding_calls.load(Ordering::SeqCst), before);
	sqlx::query("DELETE FROM memory_model_operations WHERE digest = 'capacity fixture'")
		.execute(db)
		.await
		.unwrap();

	let pending = Uuid::now_v7();
	memory::mutate(
		&store,
		&actor,
		Mutation {
			provider: reference("aidash.memory"),
			..mutation(
				&bank,
				Change::Add {
					id: pending,
					content: Content {
						evidence: vec![proof.clone()],
						..content("The conference room needs a projector.")
					},
				},
			)
		},
	)
	.await
	.unwrap();
	assert_eq!(
		projection_state(&store, pending).await.as_deref(),
		Some("PENDING")
	);

	// The recorder's explicit provider pins the index; moving its empty bank to
	// an Agent version without a memory Binding leaves only Built-in Memory.
	let mut built_in = entry(
		"agent",
		"a",
		json!({"model":reference("m"),"instructions":"Default memory","tools":[],"skills":[]}),
	);
	built_in.version = "1.1.0".into();
	registry
		.register(
			&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
			built_in,
		)
		.await
		.unwrap();
	memory::upgrade_participant(
		&store,
		&administrator(&store).await,
		recorder,
		memory::UpgradeParticipant {
			agent: EntityRef {
				id: "a".into(),
				version: "1.1.0".into(),
			},
			expected_revision: 1,
		},
	)
	.await
	.unwrap();
	let actor = administrator(&store).await;

	// The warning counts the two vectors, excluding the pending projection.
	// Disabling the index deletes the facts' embeddings, so it must be confirmed.
	let refused =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::semantic::service::configure(
				outside,
				&store,
				&actor,
				thread,
				index_change(&endpoint, 2, false, false),
			)
			.await
		}))
		.await;
	assert!(
		matches!(&refused, Err(aidash_server::Error::Conflict(message)) if message.contains("deletes the embeddings of 2 memory facts")),
		"unexpected unconfirmed change: {refused:?}"
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::semantic::service::configure(
			outside,
			&store,
			&actor,
			thread,
			index_change(&endpoint, 2, false, true),
		)
		.await
	}))
	.await
	.unwrap();
	assert_eq!(recall(&store, &bank, question).await, Recall::Empty);

	// A deletion while the index is disabled still reaches its projection, so
	// enabling the index again cannot bring the fact back.
	memory::mutate(
		&store,
		&actor,
		Mutation {
			provider: reference("aidash.memory"),
			..mutation(
				&bank,
				Change::Delete {
					id: friday,
					expected_revision: 1,
				},
			)
		},
	)
	.await
	.unwrap();
	assert_eq!(
		projection_state(&store, friday).await.as_deref(),
		Some("DELETED")
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::semantic::service::configure(
			outside,
			&store,
			&actor,
			thread,
			index_change(&endpoint, 3, true, false),
		)
		.await
	}))
	.await
	.unwrap();
	assert_eq!(
		projection_state(&store, friday).await.as_deref(),
		Some("DELETED")
	);
}

fn builtin_config() -> serde_json::Value {
	use aidash_domain::registry::bindings::memory_defaults;
	memory_defaults::definitions()
		.unwrap()
		.into_iter()
		.find(memory_defaults::is_builtin_memory)
		.unwrap()
		.config
}

/// Replay the same Run tool call after a READY projection temporarily lost
/// its vector. The original query shares no tokens with the indexed fact.
pub(super) async fn missing_vector_replay(
	f: &aidash_server::federation::Federation,
	run: aidash_domain::Run,
	thread: Uuid,
	endpoint: &str,
	fixture: BuiltinSemanticProvider,
) {
	let store = &f.store;
	let worker = Uuid::new_v4();
	let leased = store.lease_run(worker, 120).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	let run = leased;
	// Reflection inference belongs to the worker's open Stint.
	let execution = Query::select()
		.expr(Expr::value(Uuid::new_v4()))
		.columns(["tenant", "id", "agent_id", "agent_version", "node"].map(Alias::new))
		.expr(Expr::current_timestamp())
		.column(Alias::new("lease_owner"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run.id)))
		.and_where(Expr::col("lease_owner").eq(Expr::value(worker)))
		.to_owned();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::native::query(
		&Query::insert()
			.into_table(Alias::new("stints"))
			.columns(
				[
					"id",
					"tenant",
					"run_id",
					"agent_id",
					"agent_version",
					"node",
					"started_at",
					"lease_owner",
				]
				.map(Alias::new),
			)
			.from_subquery(execution)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let vector = index_change(endpoint, 1, true, false).spec.vector;
	let transport = aidash_server::bootstrap::semantic_transport(store);
	let (point, collection, payload): (Uuid, String, serde_json::Value) =
		aidash_server::database::native::query_as(
			&Query::select()
				.columns(["id", "collection", "payload"].map(Alias::new))
				.from(Alias::new("semantic_vectors"))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["id", "collection", "payload"])
		.fetch_one(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	transport
		.delete_point(&vector, &collection, point)
		.await
		.unwrap();
	let ctx = aidash_server::tool::ToolContext {
		home: aidash_server::federation::Home::new(f.clone(), run.clone()),
		store: store.clone(),
		run,
		scope: aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
	};
	let tools = aidash_server::tool::builtins();
	let reflect = &tools["memory_reflect"];
	let query = json!({"text":"water","time":null,"kinds":[],"max_tokens":8192});
	fixture
		.state
		.replay_reflection
		.store(true, Ordering::SeqCst);
	let embeddings = || fixture.state.embedding_calls.load(Ordering::SeqCst);
	let before = embeddings();
	let failed =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			reflect
				.invoke(outside, &ctx, query.clone(), "missing-vector")
				.await
		}))
		.await
		.unwrap();
	assert_eq!(failed["error"]["code"], "memory_unavailable");
	assert_eq!(fixture.state.reflection_calls.load(Ordering::SeqCst), 1);
	assert_eq!(embeddings(), before + 1);
	transport
		.upsert(&vector, &collection, point, &[0., 1., 0.], payload)
		.await
		.unwrap();
	let operation: Uuid = aidash_server::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("operation_id"))
			.from(Alias::new("memory_model_attempts"))
			.and_where(Expr::col("thread_index_fallback").eq(Expr::value(true)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.expect("the required reflection call recorded the keyword fallback");
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::native::query(
		&Query::update()
			.table(Alias::new("memory_model_attempts"))
			.value(
				Alias::new("created_at"),
				Expr::value(chrono::Utc::now() - chrono::Duration::hours(1)),
			)
			.and_where(Expr::col("operation_id").eq(Expr::value(operation)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let replayed =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			reflect.invoke(outside, &ctx, query, "missing-vector").await
		}))
		.await
		.unwrap();
	assert!(replayed.get("error").is_none(), "{replayed}");
	assert_eq!(fixture.state.reflection_calls.load(Ordering::SeqCst), 2);
	assert_eq!(
		embeddings(),
		before + 1,
		"replay must retain keyword fallback even after vector repair"
	);
}

/// A configured bank whose two facts the Thread index has embedded: the
/// Friday fact, returned, and one about plants.
async fn embedded_bank(store: &Store, thread: Uuid) -> (Bank, Evidence, Uuid) {
	let (proof, _) = super::review_lifecycle::journal_proof_with_bank(store, thread).await;
	let actor = administrator(store).await;
	let bank = Bank {
		home: aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
			.to_string(),
		tenant: "acme".into(),
		thread,
		participant: None,
	};
	memory::operate(
		store,
		&actor,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider: reference("aidash.memory"),
			bank: bank.clone(),
			action: memory::Action::ConfigureBank {
				expected_revision: 0,
			},
		},
	)
	.await
	.unwrap();
	let friday = Uuid::now_v7();
	for (id, text) in [
		(friday, "Releases are frozen on Fridays."),
		(Uuid::now_v7(), "The office plants need water."),
	] {
		memory::mutate(
			store,
			&actor,
			Mutation {
				provider: reference("aidash.memory"),
				..mutation(
					&bank,
					Change::Add {
						id,
						content: Content {
							evidence: vec![proof.clone()],
							..content(text)
						},
					},
				)
			},
		)
		.await
		.unwrap();
	}
	tokio::time::timeout(std::time::Duration::from_secs(30), async {
		while projection_state(store, friday).await.as_deref() != Some("READY") {
			aidash_server::semantic::worker::sweep(store).await.unwrap();
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("the Thread index embeds the facts");
	(bank, proof, friday)
}

/// #1823: a recall commits before its query embedding (ADR 0224), so a policy
/// change does not wait for the provider, and the recall that comes back
/// under the changed policy delivers nothing.
#[rstest]
#[tokio::test]
async fn a_policy_change_does_not_wait_for_a_recall_embedding_and_revokes_it(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[future(awt)]
	#[from(builtin_semantic_provider)]
	fixture: BuiltinSemanticProvider,
) {
	let endpoint = format!("{}/v1", fixture.server.url);
	let database = database.await;
	let (store, _registry, thread) = setup_endpoint(&database, bounds, &endpoint).await;
	let (bank, _proof, _friday) = embedded_bank(&store, thread).await;
	let actor = administrator(&store).await;
	let held = Hold::default();
	*fixture.state.hold.lock().unwrap() = Some(held.clone());
	let recalling = tokio::spawn({
		let (store, operation) = (
			store.clone(),
			recall_operation(&bank, "金曜日にデプロイしてもいい?"),
		);
		async move { memory::operate(&store, &actor, operation).await }
	});
	tokio::time::timeout(std::time::Duration::from_secs(30), held.entered.notified())
		.await
		.expect("the recall sends its query embedding");
	let revision: i64 =
		sqlx::query_scalar("SELECT revision FROM authorization_bundles WHERE tenant = 'acme'")
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
	tokio::time::timeout(
		std::time::Duration::from_secs(10),
		aidash_server::authorization::Authorization {
			pool: store.pool.clone(),
		}
		.replace(
			"acme",
			revision,
			serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"}},"policies":[
				{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
				{"id":"forget","effect":"deny","subjects":{"any":true},"actions":["memory.read"],"resources":{"kinds":["*"]}}
			]}))
			.unwrap(),
			"deployment_administrator",
		),
	)
	.await
	.expect("the policy change must not wait for the recall's provider call")
	.unwrap();
	held.release.notify_one();
	let outcome = recalling.await.unwrap();
	assert!(
		outcome
			.as_ref()
			.is_err_and(aidash_server::Error::is_forbidden),
		"a recall that comes back without memory.read delivers nothing: {outcome:?}"
	);
}

/// #1823: a write to the bank does not wait for a recall's query embedding.
/// The recall's delivery then sees the bank moved and reads again, replaying
/// its saved embedding instead of calling the provider a second time.
#[rstest]
#[tokio::test]
async fn a_write_during_a_recall_embedding_replays_it_without_a_second_request(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[future(awt)]
	#[from(builtin_semantic_provider)]
	fixture: BuiltinSemanticProvider,
) {
	let endpoint = format!("{}/v1", fixture.server.url);
	let database = database.await;
	let (store, _registry, thread) = setup_endpoint(&database, bounds, &endpoint).await;
	let (bank, proof, friday) = embedded_bank(&store, thread).await;
	let actor = administrator(&store).await;
	let held = Hold::default();
	*fixture.state.hold.lock().unwrap() = Some(held.clone());
	let before = fixture.state.embedding_calls.load(Ordering::SeqCst);
	let recalling = tokio::spawn({
		let (store, actor) = (store.clone(), actor.clone());
		let operation = recall_operation(&bank, "金曜日にデプロイしてもいい?");
		async move { memory::operate(&store, &actor, operation).await }
	});
	tokio::time::timeout(std::time::Duration::from_secs(30), held.entered.notified())
		.await
		.expect("the recall sends its query embedding");
	tokio::time::timeout(
		std::time::Duration::from_secs(10),
		memory::mutate(
			&store,
			&actor,
			Mutation {
				provider: reference("aidash.memory"),
				..mutation(
					&bank,
					Change::Add {
						id: Uuid::now_v7(),
						content: Content {
							evidence: vec![proof],
							..content("The lobby clock runs fast.")
						},
					},
				)
			},
		),
	)
	.await
	.expect("the write must not wait for the recall's provider call")
	.unwrap();
	held.release.notify_one();
	let outcome = recalling.await.unwrap().unwrap();
	let memory::Outcome::Recall(Recall::Ready { units }) = outcome else {
		panic!("the recall reads again after the write: {outcome:?}");
	};
	assert_eq!(units[0].id, friday, "the closest fact still ranks first");
	assert_eq!(
		fixture.state.embedding_calls.load(Ordering::SeqCst),
		before + 1,
		"the replay reuses the saved query embedding"
	);
}

/// #1823: an indexer claims its entry, commits, and embeds with no transaction
/// open. A writer that reschedules the entry meanwhile does not wait for the
/// call, and the indexer that lost its claim publishes nothing.
#[rstest]
#[tokio::test]
async fn an_indexer_that_lost_its_claim_during_the_embedding_publishes_nothing(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[future(awt)]
	#[from(builtin_semantic_provider)]
	fixture: BuiltinSemanticProvider,
) {
	let endpoint = format!("{}/v1", fixture.server.url);
	let database = database.await;
	let (store, _registry, thread) = setup_endpoint(&database, bounds, &endpoint).await;
	let (bank, proof, _friday) = embedded_bank(&store, thread).await;
	let actor = administrator(&store).await;
	let held = Hold {
		only: Some("lobby clock"),
		..Hold::default()
	};
	*fixture.state.hold.lock().unwrap() = Some(held.clone());
	let clock = Uuid::now_v7();
	memory::mutate(
		&store,
		&actor,
		Mutation {
			provider: reference("aidash.memory"),
			..mutation(
				&bank,
				Change::Add {
					id: clock,
					content: Content {
						evidence: vec![proof],
						..content("The lobby clock runs fast.")
					},
				},
			)
		},
	)
	.await
	.unwrap();
	let sweeping = tokio::spawn({
		let store = store.clone();
		async move { aidash_server::semantic::worker::sweep(&store).await }
	});
	tokio::time::timeout(std::time::Duration::from_secs(30), held.entered.notified())
		.await
		.expect("the indexer embeds the new fact");
	tokio::time::timeout(
		std::time::Duration::from_secs(10),
		sqlx::query("UPDATE semantic_entries SET next_attempt = now() WHERE id = $1")
			.bind(clock)
			.execute(store.pool.fixture_driver()),
	)
	.await
	.expect("the claimed entry must not stay locked during the call")
	.unwrap();
	held.release.notify_one();
	sweeping.await.unwrap().unwrap();
	assert_eq!(
		projection_state(&store, clock).await.as_deref(),
		Some("PENDING"),
		"an indexer whose claim was lost publishes nothing"
	);
	tokio::time::timeout(std::time::Duration::from_secs(30), async {
		while projection_state(&store, clock).await.as_deref() != Some("READY") {
			aidash_server::semantic::worker::sweep(&store)
				.await
				.unwrap();
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("the next sweep indexes the rescheduled entry");
}
