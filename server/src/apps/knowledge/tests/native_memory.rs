//! Real PostgreSQL tests: unit concurrency, provenance fences and native vector scopes.
#[path = "../../execution/tests/support/late_subnode.rs"]
mod late_subnode;
#[path = "../../execution/tests/support/upstream.rs"]
mod upstream;
use crate::native_database::{DatabaseFixture, database};
use aidash_application::ports::VectorIndex;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::{memory::*, registry::EntityRef};
use aidash_server::{authorization::identity::Actor, store::Store};
/// The native memory service, whose writes this suite gives Journal
/// provenance first: Built-in Memory admits a fact only with it (#1022).
mod memory {
	pub use aidash_server::apps::knowledge::services::native_memory::*;
	pub async fn mutate(
		store: &aidash_server::store::Store,
		actor: &aidash_server::authorization::identity::Actor,
		mutation: aidash_domain::memory::Mutation,
	) -> aidash_server::Result<Vec<aidash_domain::memory::Unit>> {
		let mutation = super::fixture::with_provenance(store, mutation).await;
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::apps::knowledge::services::native_memory::mutate(
				outside, store, actor, mutation,
			)
			.await
		}))
		.await
	}
	pub async fn list(
		store: &aidash_server::store::Store,
		actor: &aidash_server::authorization::identity::Actor,
		input: ReadBank,
	) -> aidash_server::Result<Vec<aidash_domain::memory::Unit>> {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::apps::knowledge::services::native_memory::list(
				outside, store, actor, input,
			)
			.await
		}))
		.await
	}
	pub async fn create_participant(
		store: &aidash_server::store::Store,
		actor: &aidash_server::authorization::identity::Actor,
		thread: uuid::Uuid,
		input: CreateParticipant,
	) -> aidash_server::Result<Participant> {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::apps::knowledge::services::native_memory::create_participant(
				outside, store, actor, thread, input,
			)
			.await
		}))
		.await
	}
	pub async fn upgrade_participant(
		store: &aidash_server::store::Store,
		actor: &aidash_server::authorization::identity::Actor,
		bank: aidash_domain::memory::Bank,
		input: UpgradeParticipant,
	) -> aidash_server::Result<Participant> {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::apps::knowledge::services::native_memory::upgrade_participant(
				outside, store, actor, bank, input,
			)
			.await
		}))
		.await
	}
	pub async fn assign_participant(
		store: &aidash_server::store::Store,
		actor: &aidash_server::authorization::identity::Actor,
		thread: uuid::Uuid,
		task: uuid::Uuid,
		input: AssignmentChange,
	) -> aidash_server::Result<Option<AssignedParticipant>> {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::apps::knowledge::services::native_memory::assign_participant(
				outside, store, actor, thread, task, input,
			)
			.await
		}))
		.await
	}
}
use reinhardt::ServerRouter as Router;
use reinhardt::query::types::IntoIden;
use reinhardt::{
	db::orm::Model,
	query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use rstest::{fixture, rstest};
use serde_json::json;
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, AtomicUsize},
};
use upstream::reply;
use uuid::Uuid;
#[path = "native_memory/admission.rs"]
mod admission;
#[path = "native_memory/builtin_semantic.rs"]
mod builtin_semantic;
#[path = "native_memory/change_matrix.rs"]
mod change_matrix;
#[path = "native_memory/memory_authority.rs"]
mod memory_authority;
#[path = "native_memory/policy_bounds.rs"]
mod policy_bounds;
#[path = "native_memory/precision.rs"]
mod precision;
#[path = "native_memory/purge.rs"]
mod purge;
#[path = "native_memory/recovery_history.rs"]
mod recovery_history;
#[path = "native_memory/review_capacity.rs"]
mod review_capacity;
#[path = "native_memory/review_delivery.rs"]
mod review_delivery;
#[path = "native_memory/review_lifecycle.rs"]
mod review_lifecycle;
#[path = "native_memory/review_regressions.rs"]
mod review_regressions;

#[rstest]
#[case::read(false)]
#[case::write(true)]
#[tokio::test]
async fn native_memory_banks_cannot_spoof_the_threads_home_node(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] write: bool,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = Bank {
		home: aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
			.to_string(),
		tenant: "acme".into(),
		thread,
		participant: None,
	};
	let id = Uuid::now_v7();
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id,
				content: content("Owned memory"),
			},
		),
	)
	.await
	.unwrap();
	let mut spoofed = bank.clone();
	spoofed.home = aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "sibling")
		.to_string();
	assert_ne!(spoofed.home, bank.home);
	if write {
		let result = memory::mutate(
			&store,
			&administrator(&store).await,
			mutation(
				&spoofed,
				Change::Add {
					id: Uuid::now_v7(),
					content: content("Spoofed memory"),
				},
			),
		)
		.await;
		assert!(
			result
				.as_ref()
				.is_err_and(aidash_server::Error::is_forbidden),
			"{result:?}"
		);
	} else {
		let result = memory::list(
			&store,
			&administrator(&store).await,
			memory::ReadBank {
				provider: builtin_memory(),
				bank: spoofed,
			},
		)
		.await;
		assert!(
			result
				.as_ref()
				.is_err_and(aidash_server::Error::is_forbidden),
			"{result:?}"
		);
	}
	let visible = memory::list(
		&store,
		&administrator(&store).await,
		memory::ReadBank {
			provider: builtin_memory(),
			bank,
		},
	)
	.await
	.unwrap();
	assert_eq!(visible.len(), 1);
	assert_eq!(visible[0].id, id);
}

#[path = "native_memory/fixture.rs"]
mod fixture;
use fixture::*;

#[rstest]
#[tokio::test]
async fn shared_policy_changes_are_idempotent_and_compare_the_observed_revision(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = Bank {
		home: aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
			.to_string(),
		tenant: "acme".into(),
		thread,
		participant: None,
	};
	let input = memory::Operation {
		operation_id: Uuid::now_v7(),
		provider: builtin_memory(),
		bank: bank.clone(),
		action: memory::Action::ConfigureBank {
			expected_revision: 0,
		},
	};
	let memory::Outcome::Settings(Some(first)) =
		memory::operate(&store, &administrator(&store).await, input.clone())
			.await
			.unwrap()
	else {
		panic!()
	};
	let memory::Outcome::Settings(Some(replay)) =
		memory::operate(&store, &administrator(&store).await, input.clone())
			.await
			.unwrap()
	else {
		panic!()
	};
	assert_eq!(first.revision, 1);
	assert_eq!(replay.revision, first.revision);
	let mut changed = input.clone();
	changed.action = memory::Action::ConfigureBank {
		expected_revision: 1,
	};
	assert!(
		memory::operate(&store, &administrator(&store).await, changed.clone())
			.await
			.is_err()
	);
	changed.operation_id = Uuid::now_v7();
	let memory::Outcome::Settings(Some(second)) =
		memory::operate(&store, &administrator(&store).await, changed)
			.await
			.unwrap()
	else {
		panic!()
	};
	assert_eq!(second.revision, 2);
	assert!(
		memory::operate(&store, &administrator(&store).await, input)
			.await
			.is_err(),
		"superseded retries cannot restore old policy"
	);
}

#[rstest]
#[tokio::test]
async fn crash_recovery_preserves_japanese_search_and_purge_erases_deleted_history(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	use aidash_server::database::native;
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let participant = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap();
	let bank = participant.bank;
	let id = Uuid::now_v7();
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id,
				content: content("東京の地下鉄は便利です。 Tokyo subway is useful."),
			},
		),
	)
	.await
	.unwrap();
	let settings: String = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::SimpleExpr::FunctionCall(
				Alias::new("current_setting").into_iden(),
				vec![Expr::value("pgroonga.enable_crash_safe").into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(settings, "on");
	let store = database.kill_and_restart(&store).await;
	let hits: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_units"))
			.and_where(reinhardt::query::SimpleExpr::CustomWithExpr(
				"? &@~ ?".into(),
				vec![Expr::col("text").into(), Expr::value("地下鉄").into()],
			))
			.and_where(Expr::col("deleted").eq(false))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert!(hits.contains(&id));
	let deletion = mutation(
		&bank,
		Change::Delete {
			id,
			expected_revision: 1,
		},
	);
	memory::mutate(&store, &administrator(&store).await, deletion.clone())
		.await
		.unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("memory_purge_jobs"))
			.value(Alias::new("purge_after"), chrono::Utc::now())
			.and_where(Expr::col("unit_id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	aidash_server::semantic::worker::sweep(&store)
		.await
		.unwrap();
	let remaining: i64 = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(Expr::col("unit_id").into()))
			.from(Alias::new("memory_history"))
			.and_where(Expr::col("unit_id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(remaining, 0);
	let store = database.kill_and_restart(&store).await;
	let removed = memory::mutate(&store, &administrator(&store).await, deletion)
		.await
		.unwrap();
	assert!(removed[0].deleted);
	assert!(
		memory::mutate(
			&store,
			&administrator(&store).await,
			mutation(
				&bank,
				Change::Add {
					id,
					content: content("reintroduced")
				}
			)
		)
		.await
		.is_err()
	);
}

#[rstest]
#[tokio::test]
async fn unit_cas_receipts_participant_separation_and_derived_fences(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let participant = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap();
	let clone = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap();
	assert_ne!(participant.id, clone.id);
	let bank = participant.bank;
	let id = Uuid::now_v7();
	let add = mutation(
		&bank,
		Change::Add {
			id,
			content: content("東京では地下鉄で移動する。"),
		},
	);
	let actor = administrator(&store).await;
	let (first, replay) = tokio::join!(
		memory::mutate(&store, &actor, add.clone()),
		memory::mutate(&store, &actor, add.clone())
	);
	assert_eq!(first.unwrap(), replay.unwrap());
	let mut changed = add.clone();
	changed.changes = vec![Change::Add {
		id,
		content: content("Different request"),
	}];
	assert!(
		memory::mutate(&store, &administrator(&store).await, changed)
			.await
			.is_err()
	);
	assert!(
		memory::list(
			&store,
			&administrator(&store).await,
			memory::ReadBank {
				provider: builtin_memory(),
				bank: clone.bank
			}
		)
		.await
		.unwrap()
		.is_empty()
	);
	let mut derived = content("Use the Tokyo subway.");
	derived.kind = Kind::World;
	derived.evidence = vec![Evidence::Unit {
		bank: bank.clone(),
		id,
		revision: 1,
	}];
	let observation = Uuid::now_v7();
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: observation,
				content: derived,
			},
		),
	)
	.await
	.unwrap();
	let a = mutation(
		&bank,
		Change::Correct {
			id,
			expected_revision: 1,
			content: content("東京では徒歩で移動する。"),
		},
	);
	let b = mutation(
		&bank,
		Change::Correct {
			id,
			expected_revision: 1,
			content: content("東京ではバスで移動する。"),
		},
	);
	let actor = administrator(&store).await;
	let (a, b) = tokio::join!(
		memory::mutate(&store, &actor, a),
		memory::mutate(&store, &actor, b)
	);
	assert_ne!(
		a.is_ok(),
		b.is_ok(),
		"only one caller-observed revision may win"
	);
	let visible = memory::list(
		&store,
		&administrator(&store).await,
		memory::ReadBank {
			provider: builtin_memory(),
			bank: bank.clone(),
		},
	)
	.await
	.unwrap();
	assert_eq!(visible.len(), 1);
	assert_eq!(visible[0].revision, 2);
	assert_eq!(visible[0].id, id);
	let entries =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::semantic::service::entries(
				outside,
				&store,
				&administrator(&store).await,
				thread,
			)
			.await
		}))
		.await
		.unwrap();
	let source = entries.iter().find(|entry| entry.id == id).unwrap();
	assert_eq!(
		source.source,
		serde_json::to_value(aidash_domain::semantic::Source::Unit { id }).unwrap()
	);
	assert_eq!(source.revision, 2);
	assert_eq!(source.metadata["unit_revision"], 2);
	assert!(
		!entries.iter().any(|entry| entry.id == observation),
		"stale bodies must be withheld from delivery"
	);
	let mut projection_tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let stale: String = aidash_server::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("state"))
			.from(Alias::new("semantic_entries"))
			.and_where(Expr::col("id").eq(Expr::value(observation)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *projection_tx)
	.await
	.unwrap();
	assert_eq!(stale, "REVOKED");
	projection_tx.rollback().await.unwrap();
	assert!(
		memory::mutate(&store, &administrator(&store).await, add)
			.await
			.is_err(),
		"an old receipt cannot deliver an obsolete body"
	);
	let mut foreign = bank.clone();
	foreign.home = "aidash://executor".into();
	assert!(
		memory::list(
			&store,
			&administrator(&store).await,
			memory::ReadBank {
				provider: builtin_memory(),
				bank: foreign
			}
		)
		.await
		.is_err()
	);
	let removed = memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Delete {
				id,
				expected_revision: 2,
			},
		),
	)
	.await
	.unwrap();
	assert!(removed[0].deleted);
	assert!(removed[0].content.text.is_empty());
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let rows = aidash_server::database::native::query(
		&Query::select()
			.columns(["deleted", "state"].map(Alias::new))
			.from(Alias::new("semantic_entries"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	assert!(rows.try_get::<bool>("deleted").unwrap());
	assert_eq!(rows.try_get::<String>("state").unwrap(), "DELETED");
	tx.rollback().await.unwrap();
	assert!(
		memory::list(
			&store,
			&administrator(&store).await,
			memory::ReadBank {
				provider: builtin_memory(),
				bank
			}
		)
		.await
		.unwrap()
		.is_empty()
	);
}

#[rstest]
#[tokio::test]
async fn pgvector_filters_scope_and_preserves_immutable_point_generations(
	#[future] database: DatabaseFixture,
) {
	use aidash_domain::semantic::{VectorConfig, VectorFilter};
	let database = database.await;
	database.tenant("acme").await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://vectors").unwrap(),
	)
	.await
	.unwrap();
	let index = aidash_server::bootstrap::semantic_transport(&store);
	let config = VectorConfig {
		provider: "postgres".into(),
		endpoint: "local".into(),
		credential_env: None,
	};
	index
		.ensure_collection(&config, "fixture", 3)
		.await
		.unwrap();
	assert!(
		index
			.ensure_collection(&config, "fixture", 4)
			.await
			.is_err()
	);
	let thread = Uuid::now_v7();
	let other = Uuid::now_v7();
	let ids: Vec<_> = (0..3).map(|_| Uuid::now_v7()).collect();
	for (id, ws, vector) in [
		(ids[0], thread, vec![1., 0., 0.]),
		(ids[1], thread, vec![0., 1., 0.]),
		(ids[2], other, vec![1., 0., 0.]),
	] {
		index
			.upsert(
				&config,
				"fixture",
				id,
				&vector,
				json!({"thread_id":ws,"tenant":"acme","entry_id":id,"revision":1,"index_revision":1}),
			)
			.await
			.unwrap();
	}
	let filter = VectorFilter {
		thread,
		tenant: "acme",
		allowed: &ids,
	};
	let results = index
		.query(&config, "fixture", &[0.9, 0.1, 0.], filter, 2048)
		.await
		.unwrap();
	assert_eq!(results.iter().map(|p| p.id).collect::<Vec<_>>(), ids[..2]);
	let denied = VectorFilter {
		thread,
		tenant: "other",
		allowed: &ids,
	};
	assert!(
		index
			.query(&config, "fixture", &[1., 0., 0.], denied, 3)
			.await
			.unwrap()
			.is_empty()
	);
	assert!(
		index
			.upsert(
				&config,
				"fixture",
				ids[0],
				&[1., 0., 0.],
				json!({"thread_id":other,"tenant":"acme"})
			)
			.await
			.is_err()
	);
	assert!(
		index
			.upsert(
				&config,
				"fixture",
				Uuid::now_v7(),
				&[0., 0., 0.],
				json!({"thread_id":thread,"tenant":"acme"})
			)
			.await
			.is_err()
	);
	index
		.delete_point(&config, "fixture", ids[0])
		.await
		.unwrap();
	assert!(
		!index
			.present(&config, "fixture", "acme", &ids[..2])
			.await
			.unwrap()
	);
	index.delete_collection(&config, "fixture").await.unwrap();
}

#[rstest]
#[tokio::test]
async fn four_arm_recall_is_native_bounded_and_model_calls_are_memoized(
	#[future] database: DatabaseFixture,
	bounds: Bounds,

	#[future(awt)]
	#[from(four_arm_recall_is_native_bounded_and_model_calls_are_memoized_provider)]
	fixture: FourArmRecallIsNativeBoundedAndModelCallsAreMemoizedProvider,
) {
	let calls = fixture.state.calls;
	let server = fixture.server;

	use std::sync::atomic::Ordering;

	let endpoint = format!("{}/v1", server.url);
	let database = database.await;
	let (store, registry, thread) = setup_endpoint(&database, bounds, &endpoint).await;
	let participant = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap();
	let bank = participant.bank;
	let id = Uuid::now_v7();
	let added = memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id,
				content: content("東京の地下鉄は便利です。 Tokyo subway is useful."),
			},
		),
	)
	.await
	.unwrap();
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		loop {
			aidash_server::semantic::worker::sweep(&store)
				.await
				.unwrap();
			let state: String = aidash_server::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("state"))
					.from(Alias::new("semantic_entries"))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap();
			assert_ne!(state, "ERROR", "native vector indexing failed");
			assert_ne!(state, "REVOKED", "native vector indexing authority failed");
			if state == "READY" {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("the native vector projection must become ready");
	let operation = memory::Operation {
		operation_id: Uuid::now_v7(),
		provider: builtin_memory(),
		bank: bank.clone(),
		action: memory::Action::Recall {
			query: RecallQuery {
				text: "東京 地下鉄 subway".into(),
				time: None,
				kinds: vec![],
				max_tokens: 8192,
			},
		},
	};
	let memory::Outcome::Recall(Recall::Ready { units }) =
		memory::operate(&store, &administrator(&store).await, operation.clone())
			.await
			.unwrap()
	else {
		panic!("native recall must return the admitted bilingual unit");
	};
	assert_eq!(units, added);
	assert_eq!(
		calls.load(Ordering::SeqCst),
		2,
		"one indexing call and one Recall embedding"
	);
	let _ = memory::operate(&store, &administrator(&store).await, operation)
		.await
		.unwrap();
	assert_eq!(
		calls.load(Ordering::SeqCst),
		2,
		"an exact retry reuses its durable model attempt"
	);
	let no_space = memory::Operation {
		operation_id: Uuid::now_v7(),
		provider: builtin_memory(),
		bank: bank.clone(),
		action: memory::Action::Recall {
			query: RecallQuery {
				text: "東京".into(),
				time: None,
				kinds: vec![],
				max_tokens: 1,
			},
		},
	};
	assert!(matches!(
		memory::operate(&store, &administrator(&store).await, no_space)
			.await
			.unwrap(),
		memory::Outcome::Recall(Recall::NoSpace)
	));
	// The immutable Registry relationship protects roles from deletion.
	let delete = Query::delete()
		.from_table(Alias::new("registry"))
		.and_where(Expr::col("id").eq("e"))
		.to_string(PostgresQueryBuilder);
	assert!(
		aidash_server::database::native::query(&delete)
			.execute(store.pool.in_scope(&TEST_FIXTURE))
			.await
			.is_err()
	);
	let _ = registry;
	// No arbitrary JSON memory table survives fresh schema creation.
	let tables = Query::select()
		.column(Alias::new("table_name"))
		.from((Alias::new("information_schema"), Alias::new("tables")))
		.and_where(Expr::col("table_name").is_in(["memory", "semantic_agent_memory"]))
		.to_string(PostgresQueryBuilder);
	assert!(
		aidash_server::database::native::query(&tables)
			.fetch_all(store.pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap()
			.is_empty()
	);
	drop(server);
}

/// Built-in Memory selects facts once at Run start and rechecks them before
/// inference. Its optional recall transaction and the accepted model-response
/// transaction are separate; failure must not invent reads or accept a response.
async fn wait_for_memory_unit_projection(store: &Store, id: Uuid) {
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		loop {
			aidash_server::semantic::worker::sweep(store).await.unwrap();
			let state: String = aidash_server::database::native::query_scalar(
				&Query::select()
					.column("state")
					.from("semantic_entries")
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
			.await
			.unwrap();
			assert_ne!(state, "ERROR", "Unit indexing failed");
			assert_ne!(state, "REVOKED", "Unit indexing authority failed");
			if state == "READY" {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("the Unit must be indexed before testing delivery");
}

#[rstest]
#[case::success("success")]
#[case::reflection("reflection")]
#[case::missing_vector("missing_vector")]
#[case::recall_commit_failure("commit_failure")]
#[case::accepted_save_failure("accepted_save_failure")]
#[case::accepted_lease_lost("accepted_lease_lost")]
#[case::recall_read_revoked("recall_read_revoked")]
#[case::unrelated_bank_denied("unrelated_bank_denied")]
#[case::node_published("node_published")]
#[case::node_published_denied("node_published_denied")]
#[tokio::test]
async fn initial_memory_reads_obey_commit_and_authority_boundaries(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] delivery: &str,

	#[future(awt)]
	#[from(initial_memory_reads_obey_commit_and_authority_boundaries_provider)]
	#[with(delivery == "reflection")]
	fixture: InitialMemoryReadsObeyCommitAndAuthorityBoundariesProvider,
	#[future]
	#[from(builtin_semantic::builtin_semantic_provider)]
	replay_provider: builtin_semantic::BuiltinSemanticProvider,
	runtime_controls: RuntimeControls,
) {
	let id = fixture.state.id;
	let reflect = fixture.state.reflect;
	let captured = fixture.state.captured;
	let invalidate = fixture.state.invalidate;
	let provider = fixture.server;

	use aidash_domain::{NewTask, qualified_agent};
	use aidash_server::{authorization::Authorization, config::Config, federation::Federation};

	let reflection_id = Uuid::now_v7();

	let replay = if delivery == "missing_vector" {
		Some(replay_provider.await)
	} else {
		None
	};
	let endpoint = format!(
		"{}/v1",
		replay.as_ref().map_or(&provider.url, |p| &p.server.url)
	);
	let database = database.await;
	// Recalled Units must fit even as the Agent's default tool schemas evolve.
	let (store, registry, thread) = setup_endpoint_flags_with_window(
		&database,
		bounds,
		&endpoint,
		(false, false, false),
		65_536,
	)
	.await;
	let shared_denied = matches!(delivery, "unrelated_bank_denied" | "node_published_denied");
	let different_thread = matches!(delivery, "node_published" | "node_published_denied");
	let primary = builtin_memory();
	let agent_ref = reference("a");
	let authorization = Authorization {
		pool: store.pool.clone(),
	};
	let owner = qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
		&agent_ref.id,
		&agent_ref.version,
	);
	let policy = json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},owner.clone():{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]});
	authorization
		.replace(
			"acme",
			1,
			serde_json::from_value(policy.clone()).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	for id in ["m", "e", "a"] {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| { authorization
			.set_catalog(outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&reference(id),
				0,
				true,
				"deployment_administrator",
			).await })).await
			// The fixture Subject may have approved it already.
			.ok();
	}
	let issued = authorization
		.issue_credential("acme", "alice", 3600, "deployment_administrator")
		.await
		.unwrap();
	let actor = authorization.authenticate(&issued.token).await.unwrap();
	let Actor::Subject(identity) = &actor else {
		panic!("subject fixture");
	};
	let participant = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: agent_ref.clone(),
		},
	)
	.await
	.unwrap();
	let mut initial = mutation(
		&participant.bank,
		Change::Add {
			id,
			content: content(if replay.is_some() {
				"The office plants need water."
			} else {
				"東京の地下鉄を利用する。 Use the subway in Tokyo."
			}),
		},
	);
	initial.provider = primary.clone();
	memory::mutate(&store, &actor, initial).await.unwrap();
	wait_for_memory_unit_projection(&store, id).await;

	let shared_unit = Uuid::now_v7();
	let shared_thread = if different_thread {
		store
			.create_thread(
				&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
				"alice",
				"Published transport memory",
			)
			.await
			.unwrap()
			.id
	} else {
		thread
	};
	if shared_denied || different_thread {
		let shared = Bank {
			thread: shared_thread,
			participant: None,
			..participant.bank.clone()
		};
		memory::operate(
			&store,
			&actor,
			memory::Operation {
				operation_id: Uuid::now_v7(),
				provider: primary.clone(),
				bank: shared.clone(),
				action: memory::Action::ConfigureBank {
					expected_revision: 0,
				},
			},
		)
		.await
		.unwrap();
		let mut addition = mutation(
			&shared,
			Change::Add {
				id: shared_unit,
				content: content("Shared Tokyo subway source"),
			},
		);
		addition.provider = primary.clone();
		memory::mutate(&store, &actor, addition).await.unwrap();
		aidash_server::semantic::worker::sweep(&store)
			.await
			.unwrap();
	}
	if matches!(delivery, "commit_failure" | "accepted_save_failure") {
		// DDL exception: Reinhardt Query cannot express deferred constraint
		// triggers. Fail either the optional Run-start recall commit or the
		// later transaction that accepts the model response into its Journal.
		// Only the table owner can add a trigger; the server role holds DML.
		let owner: aidash_server::database::native::Pool =
			crate::native_database::owner_pool(store.pool.fixture_driver())
				.await
				.into();
		let mut tx = owner.begin(&TEST_FIXTURE).await.unwrap();
		let trigger = if delivery == "commit_failure" {
			"AFTER INSERT ON memory_run_reads DEFERRABLE INITIALLY DEFERRED FOR EACH ROW"
		} else {
			"AFTER UPDATE ON task_executions DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (jsonb_array_length(COALESCE(NEW.context->'source_deliveries', '[]'::jsonb)) > jsonb_array_length(COALESCE(OLD.context->'source_deliveries', '[]'::jsonb)))"
		};
		let ddl = [
			"CREATE FUNCTION reject_context_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'fixture context commit failure'; END $$".to_owned(),
			format!("CREATE CONSTRAINT TRIGGER reject_context_commit {trigger} EXECUTE FUNCTION reject_context_commit()"),
		];
		for ddl in ddl {
			aidash_server::database::native::query(&ddl)
				.execute(&mut *tx)
				.await
				.unwrap();
		}
		tx.commit().await.unwrap();
	}

	let task = store
		.create_task(
			&TEST_FIXTURE,
			thread,
			&NewTask {
				task_model: None,
				title: "Tokyo transport".into(),
				description: "移動方法を確認する".into(),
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
	memory::assign_participant(
		&store,
		&actor,
		thread,
		task.id,
		memory::AssignmentChange {
			task_revision: task.revision,
			expected: None,
			target: Some(memory::AssignedParticipant {
				participant_id: participant.id,
				participant_revision: participant.revision,
			}),
		},
	)
	.await
	.unwrap();
	let f = Federation {
		sandbox: Default::default(),
		registry,
		config: Config {
			smtp: None,
			scratch_policy: Default::default(),
			egress_prices: Default::default(),
			credential_max_seconds: 90 * 24 * 60 * 60,
			tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
				aidash_domain::offering::Offering::SelfHosted,
			),
			deployment: store.deployment.clone(),
			endpoint: "http://127.0.0.1:1".into(),
			database_url: database.url.clone(),
			nats_url: "nats://127.0.0.1:1".into(),

			web_dir: "web/dist".into(),
			lease_seconds: 30,
			demo_data: false,
			oidc: None,
			federation: true,
			deployment_key: None,
			sign_in: None,
			marketplace: aidash_server::config::marketplace::MarketplaceSettings {
				endpoint: None,
				connections: Vec::new(),
				poll_seconds: 60,
			},
			common_auth: None,
			common_issuers: None,
			tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
			preview: None,
			dashboard_origin: "http://localhost:3000".into(),
			transaction_seed_key: [7; 32],
			upload_expiry_seconds: 86_400,
		},
		store,
		client: runtime_controls.client,
		notify: runtime_controls.notify,
	};
	aidash_server::authorization::execution::claim(
		&f,
		identity,
		task.id,
		task.revision,
		&agent_ref,
	)
	.await
	.unwrap();
	// The fixture's completed Journal Runs share the Thread; take the claimed one.
	let run = f
		.store
		.runs(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == task.id)
		.unwrap();
	if let Some(provider) = replay {
		builtin_semantic::missing_vector_replay(&f, run, thread, &endpoint, provider).await;
		return;
	}
	if shared_denied {
		let mut denied = policy.clone();
		denied["policies"].as_array_mut().unwrap().push(json!({
			"id":"deny-unrelated-bank","effect":"deny","subjects":{"any":true},
			"actions":["memory.read"],"resources":{"kinds":["memory"]},
			"condition":{"op":"eq","left":{"source":"resource","path":"/shared"},"right":{"source":"literal","value":true}}
		}));
		authorization
			.replace(
				"acme",
				2,
				serde_json::from_value(denied).unwrap(),
				"deployment_administrator",
			)
			.await
			.unwrap();
		let denied_bank = Bank {
			thread: shared_thread,
			participant: None,
			..participant.bank.clone()
		};
		let denied_read = memory::list(
			&f.store,
			&actor,
			memory::ReadBank {
				provider: primary.clone(),
				bank: denied_bank,
			},
		)
		.await;
		assert!(
			denied_read
				.as_ref()
				.is_err_and(aidash_server::Error::is_forbidden),
			"the excluded Bank must really deny reads: {denied_read:?}"
		);
	}
	if delivery == "accepted_lease_lost" {
		*invalidate.lock().unwrap() = Some((f.store.clone(), run.id));
	}
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	if reflect || delivery == "recall_read_revoked" {
		worker.worker_once().await.unwrap();
		let recalled = f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
		assert_eq!(recalled.phase().as_str(), "THINKING");
		let sources: Vec<_> = recalled
			.context
			.history
			.iter()
			.filter_map(|entry| match &entry.event {
				aidash_domain::context::ContextEvent::MemoryRecall { sources, .. } => {
					Some(sources.as_slice())
				}
				_ => None,
			})
			.flatten()
			.collect();
		assert_eq!(sources.len(), 1, "initial recall sources: {sources:?}");
		assert!(matches!(sources[0], Evidence::Unit { id: source, .. } if *source == id));
	}
	// Introduce a new fact only after the successful initial recall. A failed
	// reflection must not add it to the Run's already accepted read roots.
	if reflect {
		memory::mutate(
			&f.store,
			&actor,
			mutation(
				&participant.bank,
				Change::Add {
					id: reflection_id,
					content: content("Reflection-only ancestor"),
				},
			),
		)
		.await
		.unwrap();
		wait_for_memory_unit_projection(&f.store, reflection_id).await;
	}
	if delivery == "recall_read_revoked" {
		let mut revoked = policy;
		revoked["policies"].as_array_mut().unwrap().push(json!({
			"id":"recall-revocation","effect":"deny","subjects":{"ids":[owner]},
			"actions":["memory.read"],"resources":{"kinds":["memory"]}
		}));
		authorization
			.replace(
				"acme",
				2,
				serde_json::from_value(revoked).unwrap(),
				"deployment_administrator",
			)
			.await
			.unwrap();
		worker.worker_once().await.unwrap();
		let stopped = f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
		assert!(
			captured.lock().unwrap().is_empty(),
			"revoked facts never reach inference"
		);
		assert_eq!(
			stopped.control,
			aidash_domain::RunControl::Paused,
			"{:?}",
			stopped.causes
		);
		assert!(
			stopped.causes.current_wait.is_some(),
			"the authority refusal is recorded"
		);
		let reads: Vec<Uuid> = aidash_server::database::native::query_scalar(
			&Query::select()
				.column("unit_id")
				.from("memory_run_reads")
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(f.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		assert_eq!(
			reads,
			vec![id],
			"revocation does not erase the accepted read history"
		);
		return;
	}
	let accepted_save_rejected =
		matches!(delivery, "accepted_save_failure" | "accepted_lease_lost");
	for _ in 0..4 {
		let attempt =
			tokio::time::timeout(std::time::Duration::from_secs(15), worker.worker_once())
				.await
				.expect("native inference and explicit recall must not deadlock");
		if !matches!(delivery, "accepted_save_failure" | "accepted_lease_lost") {
			attempt.unwrap();
		}

		if (accepted_save_rejected || delivery == "commit_failure")
			&& !captured.lock().unwrap().is_empty()
		{
			break;
		}
		if (shared_denied || different_thread) && !captured.lock().unwrap().is_empty() {
			break;
		}
		if (reflect && captured.lock().unwrap().len() > 1)
			|| (!reflect
				&& !captured.lock().unwrap().is_empty()
				&& f.store
					.run(&TEST_FIXTURE, run.id)
					.await
					.unwrap()
					.phase()
					.as_str() == "READY")
		{
			break;
		}
	}
	if shared_denied || different_thread {
		let requests = captured.lock().unwrap().clone();
		let accepted = f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
		assert_eq!(
			requests.len(),
			1,
			"the excluded Bank must not block inference: {:?}",
			accepted.causes
		);
		assert_eq!(accepted.causes.current_wait, None);
		let primary_text = "東京の地下鉄を利用する。 Use the subway in Tokyo.";
		let shared_text = "Shared Tokyo subway source";
		let request = requests[0].to_string();
		assert!(
			request.contains(primary_text),
			"the selected fact must reach the model: {request}"
		);
		assert_eq!(
			request.contains(shared_text),
			!shared_denied,
			"only permitted Node-shared memory reaches inference: {request}"
		);
		let mut reads: Vec<Uuid> = aidash_server::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("unit_id"))
				.from(Alias::new("memory_run_reads"))
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(f.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		reads.sort_unstable();
		let mut expected = vec![id];
		if !shared_denied {
			expected.push(shared_unit);
			expected.sort_unstable();
		}
		assert_eq!(reads, expected, "only delivered facts earn full reads");
		drop(provider);
		return;
	}
	if delivery == "commit_failure" {
		// The Run-start recall never degrades (#1450): the injected commit failure
		// is not transient, so it fails the Starting step and the Run, and the
		// model is never called.
		let frames = captured.lock().unwrap().clone();
		assert!(frames.is_empty(), "the model must not run: {frames:?}");
		let stored = f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
		let reads: Vec<Uuid> = aidash_server::database::native::query_scalar(
			&Query::select()
				.column("unit_id")
				.from("memory_run_reads")
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(f.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		assert!(
			reads.is_empty(),
			"a rejected recall commit leaves no read: {reads:?}"
		);
		assert!(
			!stored.context.history.iter().any(|entry| matches!(
				entry.event,
				aidash_domain::context::ContextEvent::MemoryRecall { .. }
			)),
			"a failed recall is not recorded as a recall"
		);
		assert!(
			stored
				.causes
				.end_detail()
				.is_some_and(|error| error.contains("fixture context")),
			"the injected recall failure must be observed: {:?}",
			stored.causes
		);
		drop(provider);
		return;
	}
	if accepted_save_rejected {
		let frames = captured.lock().unwrap().clone();
		assert_eq!(frames.len(), 1, "the model was called exactly once");
		let stored = f.store.run(&TEST_FIXTURE, run.id).await.unwrap();
		let reads: Vec<Uuid> = aidash_server::database::native::query_scalar(
			&Query::select()
				.column("unit_id")
				.from("memory_run_reads")
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(f.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		assert_eq!(
			reads,
			vec![id],
			"the successful Run-start recall remains durable"
		);
		assert_eq!(
			frames[0]["snapshot"]["memory_recall"]["facts"][0]["id"],
			json!(id)
		);
		assert!(
			stored.context.source_deliveries.is_empty(),
			"a rejected model response adopts no source deliveries"
		);
		assert!(
			!stored.context.history.iter().any(|entry| matches!(
				entry.event,
				aidash_domain::context::ContextEvent::Assistant { .. }
			)),
			"a rejected model response is not journaled"
		);
		if delivery == "accepted_save_failure" {
			assert!(
				stored
					.causes
					.explanation()
					.is_some_and(|error| error.contains("fixture context")),
				"the injected acceptance failure must be reached: {:?}",
				stored.causes
			);
		}
		drop(provider);
		return;
	}
	if reflect {
		let frames = captured.lock().unwrap().clone();
		assert_eq!(
			frames.len(),
			2,
			"inference followed by the failing reflection model call"
		);
		assert!(
			frames[1]["context"]
				.as_array()
				.unwrap()
				.iter()
				.any(|unit| unit["id"] == json!(reflection_id)),
			"reflection must recall the new Unit before failing: {:?}",
			frames[1]["context"]
		);
		let reads: Vec<Uuid> = aidash_server::database::native::query_scalar(
			&Query::select()
				.column("unit_id")
				.from("memory_run_reads")
				.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(f.store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		assert_eq!(
			reads,
			vec![id],
			"failed reflection must discard its new roots and retain the initial recall"
		);

		drop(provider);
		return;
	}
	let run_error = f.store.run(&TEST_FIXTURE, run.id).await.unwrap().causes;
	assert_eq!(
		captured.lock().unwrap().len(),
		1,
		"Run error: {run_error:?}"
	);
	let first = captured.lock().unwrap()[0]["snapshot"]["memory_recall"].clone();
	assert_eq!(first["status"], "ready", "initial recall: {first}");
	assert_eq!(
		first["facts"][0]["id"],
		json!(id),
		"initial recall: {first}"
	);
	let bound: Uuid = aidash_server::database::native::query_scalar(
		&Query::select()
			.column("participant_id")
			.from("memory_run_bindings")
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(f.store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(bound, participant.id);
	let index =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::semantic::service::get_index(outside, &f.store, &actor, thread).await
		}))
		.await
		.unwrap();
	let configuration = serde_json::from_value(index.spec.clone()).unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::semantic::service::configure(
			outside,
			&f.store,
			&administrator(&f.store).await,
			thread,
			aidash_server::semantic::ConfigureIndex {
				expected_revision: index.revision,
				acknowledge_memory_embeddings: false,
				spec: configuration,
			},
		)
		.await
	}))
	.await
	.unwrap();
	// Built-in Memory has no embedding role of its own (memory_defaults), so
	// its Units follow the Thread index generation and the explicit Reindex
	// action does not apply to it.
	aidash_server::semantic::worker::sweep(&f.store)
		.await
		.unwrap();
	aidash_server::authorization::execution::details(&f, identity, run.id)
		.await
		.expect("index-only generation cannot invalidate canonical Run reads");
	// A built-in writer's own correction is forgiven, not fenced (#852
	// decision 8); memory_reads tests cover that outcome, so the Run is not
	// driven further here.
	drop(provider);
}

#[rstest]
#[tokio::test]
async fn learning_rejects_uncertain_effects_and_reads_complete_canonical_results(
	#[future] database: DatabaseFixture,
	bounds: Bounds,

	#[future(awt)]
	#[from(learning_rejects_uncertain_effects_and_reads_complete_canonical_results_provider)]
	fixture: LearningRejectsUncertainEffectsAndReadsCompleteCanonicalResultsProvider,
) {
	let captured = fixture.state.captured;
	let server = fixture.server;

	use aidash_server::database::native;

	let endpoint = format!("{}/v1", server.url);
	let database = database.await;
	// This fixture includes complete journal bodies and the structured extraction
	// schema. Admission still fails explicitly if their whole request exceeds
	// the pinned allowance; do not rely on a truncated journal to make it fit.
	let (store, registry, thread) =
		setup_endpoint_flags(&database, bounds, &endpoint, (true, false, false)).await;

	let authorization = aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	};
	let owner = aidash_domain::qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
		"a",
		"1.0.0",
	);
	let claimant = owner.clone();
	authorization.replace("acme",1,serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},owner:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")}},"policies":[{"id":"learning","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]})).unwrap(),"deployment_administrator").await.unwrap();
	for id in ["m", "e", "a"] {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| { authorization
			.set_catalog(outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&reference(id),
				0,
				true,
				"deployment_administrator",
			).await })).await
			// The fixture Subject may have approved it already.
			.ok();
	}
	let credential = authorization
		.issue_credential("acme", "alice", 3600, "deployment_administrator")
		.await
		.unwrap();
	let Actor::Subject(_identity) = authorization.authenticate(&credential.token).await.unwrap()
	else {
		panic!("learning authority");
	};
	let participant = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap();
	let source_id = Uuid::now_v7();
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&participant.bank,
			Change::Add {
				id: source_id,
				content: content("東京の根拠。 Original admitted source."),
			},
		),
	)
	.await
	.unwrap();
	let task = store
		.create_task(
			&TEST_FIXTURE,
			thread,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Canonical learning".into(),
				description: "Read complete results".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"deployment_administrator",
			None,
		)
		.await
		.unwrap();
	// Built-in Memory extracts with the Run's own model (ADR 0126), which it
	// reads from the Run's Binding snapshot. Claim a probe Task to obtain the
	// snapshot a real claim pins for Agent `a`.
	let probe = store
		.create_task(
			&TEST_FIXTURE,
			thread,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Snapshot probe".into(),
				description: "Pin Agent a".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"deployment_administrator",
			None,
		)
		.await
		.unwrap();
	let agent = registry
		.get(
			&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
			"a",
			"1.0.0",
		)
		.await
		.unwrap();
	store
		.claim(
			&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
			probe.id,
			probe.revision,
			&claimant,
			&agent,
		)
		.await
		.unwrap();
	let probe_context: serde_json::Value = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("context"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(probe.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	let context = probe_context;
	let id = Uuid::now_v7();
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(id),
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
						"context",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(id))
						.expr(Expr::value(task.id))
						.expr(Expr::value(thread))
						.expr(Expr::value(
							aidash_domain::nodes::NodeAddress::derived(
								store.deployment.as_str(),
								"acme",
							)
							.to_string(),
						))
						.expr(Expr::value(
							aidash_domain::nodes::NodeName::derived("acme").to_string(),
						))
						.expr(Expr::value("a"))
						.expr(Expr::value("1.0.0"))
						.expr(Expr::value("COMPLETED"))
						.expr(Expr::value(pending))
						.expr(Expr::value(1_i64))
						.expr(Expr::value("acme"))
						.expr(Expr::value(context.clone()))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_run_reads"))
			.columns(["run_id", "unit_id", "revision", "tenant"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(id))
					.expr(Expr::value(source_id))
					.expr(Expr::value(1_i64))
					.expr(Expr::value("acme"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("run_task_snapshots"))
			.columns(
				[
					"id",
					"run_id",
					"task_revision",
					"step",
					"input_seq",
					"body",
					"captured_at",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(Uuid::now_v7()))
					.expr(Expr::value(id))
					.expr(Expr::value(task.revision))
					.expr(Expr::value(0_i32))
					.expr(Expr::value(0_i64))
					.expr(Expr::value(serde_json::to_value(&task).unwrap()))
					.expr(Expr::value(chrono::Utc::now()))
					.expr(Expr::value("acme"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_update_for(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(task.id)],
		false,
		|update| {
			update
				.value(
					Alias::new("description"),
					"Edited after execution; never substitute this text.",
				)
				.and_where(Expr::col("id").eq(Expr::value(task.id)));
		},
	)
	.await
	.unwrap();

	let full_result = format!("{}Exact tail: 結果の末尾。", "record ".repeat(180));
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_run_bindings"))
			.columns(
				[
					"run_id",
					"participant_id",
					"participant_revision",
					"provider_id",
					"provider_version",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(id))
					.expr(Expr::value(participant.id))
					.expr(Expr::value(participant.revision))
					.expr(Expr::value(builtin_memory().id))
					.expr(Expr::value(builtin_memory().version))
					.expr(Expr::value("acme"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("invocations"))
			.columns(
				[
					"idempotency_key",
					"run_id",
					"tool",
					"input",
					"status",
					"result",
					"replay_safe",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value("canonical"))
					.expr(Expr::value(id))
					.expr(Expr::value("echo"))
					.expr(Expr::value(json!({"input":"complete"})))
					.expr(Expr::value("UNCERTAIN"))
					.expr(Expr::value(json!({"body":full_result})))
					.expr(Expr::value(false))
					.expr(Expr::value("acme"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let execution = aidash_server::apps::identity::models::AuthorizationExecution::build()
		.run_id(id)
		.task_id(task.id)
		.thread_id(thread)
		.tenant("acme")
		.credential(credential.credential.id)
		.root_subject("alice")
		.subject_chain(vec![
			"alice".into(),
			aidash_domain::qualified_agent(
				&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
				"a",
				"1.0.0",
			),
		])
		.finish();
	// The authorization row holds a row-level policy; seed it in a scope.
	store
		.pool
		.atomic(&TEST_FIXTURE, async |tx| {
			aidash_server::apps::identity::models::AuthorizationExecution::objects()
				.create_with_conn(tx, &execution)
				.await?;
			Ok(())
		})
		.await
		.unwrap();

	let run = store.run(&TEST_FIXTURE, id).await.unwrap();
	let proof = Evidence::Run {
		id,
		revision: run.revision,
		digest: aidash_domain::semantic::indexing::content_digest(
			&serde_json::to_string(&run).unwrap(),
		),
	};
	let operation = memory::Operation {
		operation_id: Uuid::now_v7(),
		provider: builtin_memory(),
		bank: participant.bank.clone(),
		action: memory::Action::Learn { run: proof.clone() },
	};
	let rejection = memory::operate(&store, &administrator(&store).await, operation)
		.await
		.unwrap_err();
	assert!(
		matches!(&rejection,aidash_server::Error::Conflict(detail) if detail.contains("uncertain effects")),
		"{rejection:?}"
	);
	assert!(
		captured.lock().unwrap().is_empty(),
		"uncertain effects must be rejected before extraction"
	);
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("invocations"))
			.value(Alias::new("status"), "COMPLETED")
			.and_where(Expr::col("run_id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let spend = async |root_subject: &str, node: Option<&str>| {
		let mut query = Query::select();
		query
			.expr(reinhardt::query::Func::sum(Expr::col("unpriced_calls").into()).cast_as("int8"))
			.from("budget_spend")
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("root_subject").eq(root_subject));
		if let Some(node) = node {
			query.and_where(Expr::col("node").eq(node));
		}
		let total: Option<i64> = sqlx::query_scalar(&query.to_string(PostgresQueryBuilder))
			.fetch_one(store.pool.fixture_driver())
			.await
			.unwrap();
		total.unwrap_or_default()
	};
	let billed_before = spend("alice", None).await;

	// Built-in Memory extracts offloaded Journal ranges automatically.
	// Persist the complete result, including its tail, and the task as it
	// was observed. Neither the UI preview nor a subsequent edit is input.
	let canonical = async |table: &str, column: &str| {
		sqlx::query_scalar::<_, serde_json::Value>(
			&Query::select()
				.column(Alias::new(column))
				.from(Alias::new(table))
				.and_where(Expr::col("run_id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap()
	};
	let mut result = canonical("invocations", "result").await;
	result["observed_task"] = canonical("run_task_snapshots", "body").await;
	let event = json!({"kind":"tool","call":{"id":"canonical","name":"echo","arguments":{"input":"complete"}},"result":result});
	let digest = aidash_domain::registry::rules::digest(&event);
	let job = Uuid::now_v7();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("run_context_events"))
			.columns(["run_id", "seq", "origin", "event", "digest", "tenant"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(id))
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
	let now = chrono::Utc::now();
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
					.expr(Expr::value(job))
					.column(Alias::new("bank_id"))
					.expr(Expr::value(builtin_memory().id))
					.expr(Expr::value(builtin_memory().version))
					.expr(Expr::value("learn"))
					.expr(Expr::value(
						json!({"kind":"offloaded_range","run":id,"from":1,"through":1}),
					))
					.expr(Expr::value(json!({"tenant":"acme","credential":credential.credential.id,"subject":"alice","subjects":["alice",claimant]})))
					.expr(Expr::value("pending"))
					.expr(Expr::value(0_i32))
					.expr(Expr::value(now))
					.expr(Expr::value(now))
					.expr(Expr::value(now))
					.expr(Expr::value("acme"))
					.from(Alias::new("memory_units"))
					.and_where(Expr::col("id").eq(Expr::value(source_id)))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	aidash_server::semantic::worker::sweep(&store)
		.await
		.unwrap();
	let (state, error): (String, Option<String>) = sqlx::query_as(
		&Query::select()
			.columns(["state", "last_error_detail"].map(Alias::new))
			.from(Alias::new("memory_engine_jobs"))
			.and_where(Expr::col("id").eq(Expr::value(job)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		state,
		"complete",
		"{error:?}, requests={}",
		captured.lock().unwrap().len()
	);
	let attribution: (String, Option<Uuid>, Option<Uuid>) = sqlx::query_as(
		&Query::select()
			.columns(["node", "run_id", "stint_id"])
			.from("model_calls")
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("purpose").eq("memory_role"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		attribution,
		(
			aidash_domain::nodes::NodeName::derived("acme").to_string(),
			None,
			None
		)
	);
	assert_eq!(spend("alice", None).await, billed_before);
	assert!(spend("", Some(&attribution.0)).await > 0);

	let extracted: serde_json::Value =
		serde_json::from_str(captured.lock().unwrap()[0]["text"].as_str().unwrap()).unwrap();
	assert_eq!(extracted[0]["result"]["body"], full_result);
	assert_eq!(
		extracted[0]["result"]["observed_task"]["description"],
		"Read complete results"
	);
	assert!(
		full_result.len() > 1024,
		"fixture must exceed the UI preview limit"
	);
	let actor = authorization.authenticate(&credential.token).await.unwrap();
	let learned = memory::list(
		&store,
		&actor,
		memory::ReadBank {
			provider: builtin_memory(),
			bank: participant.bank.clone(),
		},
	)
	.await
	.unwrap()
	.into_iter()
	.filter(|unit| unit.id != source_id)
	.collect::<Vec<_>>();
	assert_eq!(learned.len(), 2);
	for unit in &learned {
		assert_eq!(unit.content.verification, Verification::Recorded);
		assert_eq!(
			unit.content.evidence,
			vec![Evidence::JournalRange {
				run_id: id,
				from_seq: 1,
				through_seq: 1
			}]
		);
	}
	let learned_id = learned
		.iter()
		.find(|unit| unit.content.learning == Learning::Fact)
		.unwrap()
		.id;
	let origins: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("memory_unit_run_origins"))
			.and_where(Expr::col("unit_id").eq(Expr::value(learned_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(
		origins,
		vec![id],
		"automatic admission preserves the originating Run"
	);
	let correction_run = completed_run(&store, &participant.bank).await;
	let mut correction = content("Human correction / 人による修正");
	correction.evidence = vec![journal_range(&store, correction_run).await];
	memory::mutate(
		&store,
		&actor,
		mutation(
			&participant.bank,
			Change::Correct {
				id: learned_id,
				expected_revision: 1,
				content: correction,
			},
		),
	)
	.await
	.unwrap();
	let mut after: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("run_id"))
			.from(Alias::new("memory_unit_run_origins"))
			.and_where(Expr::col("unit_id").eq(Expr::value(learned_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	let mut expected = vec![id, correction_run];
	expected.sort_unstable();
	after.sort_unstable();
	assert_eq!(
		after, expected,
		"later human edits cannot erase origin-owned budget lineage"
	);
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&participant.bank,
			Change::Correct {
				id: source_id,
				expected_revision: 1,
				content: content("Corrected current source. 修正済みの根拠。"),
			},
		),
	)
	.await
	.unwrap();
	let withdrawn = memory::operate(
		&store,
		&administrator(&store).await,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider: builtin_memory(),
			bank: participant.bank.clone(),
			action: memory::Action::Learn { run: proof },
		},
	)
	.await
	.unwrap_err();
	assert!(
		matches!(
			&withdrawn,
			aidash_server::Error::ForbiddenBecause(_) | aidash_server::Error::Conflict(_)
		),
		"withdrawn source must reject extraction before model dispatch: {withdrawn:?}"
	);
	assert_eq!(
		captured.lock().unwrap().len(),
		1,
		"withdrawn Run provenance must be rejected before another model call"
	);
	let memory::Outcome::Candidates(pending) = memory::operate(
		&store,
		&administrator(&store).await,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider: builtin_memory(),
			bank: participant.bank,
			action: memory::Action::Candidates,
		},
	)
	.await
	.unwrap() else {
		panic!("candidate listing")
	};
	assert!(
		pending.is_empty(),
		"automatic learning creates no review work"
	);
	drop(server);
}

#[derive(Clone)]
struct FourArmRecallIsNativeBoundedAndModelCallsAreMemoizedState {
	calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}
#[fixture]
fn four_arm_recall_is_native_bounded_and_model_calls_are_memoized_state()
-> FourArmRecallIsNativeBoundedAndModelCallsAreMemoizedState {
	FourArmRecallIsNativeBoundedAndModelCallsAreMemoizedState {
		calls: Arc::new(AtomicUsize::new(0)),
	}
}
#[fixture]
fn four_arm_recall_is_native_bounded_and_model_calls_are_memoized_router(
	#[from(four_arm_recall_is_native_bounded_and_model_calls_are_memoized_state)]
	state: FourArmRecallIsNativeBoundedAndModelCallsAreMemoizedState,
) -> std::sync::Arc<Router> {
	use std::sync::atomic::Ordering;
	let calls = state.calls.clone();
	let served = calls.clone();
	std::sync::Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/embeddings", http::Method::POST, reply(move |request: reinhardt::Request| {let input = request.json::<serde_json::Value>().unwrap();
        let served = served.clone();
        async move { served.fetch_add(1,Ordering::SeqCst); reinhardt::Response::ok().with_json(&json!({"model":input["model"],"data":[{"index":0,"embedding":[1.0,0.1,0.0]}],"usage":{"prompt_tokens":1,"total_tokens":1}})).unwrap() }
    })).into_server_router())
}
struct FourArmRecallIsNativeBoundedAndModelCallsAreMemoizedProvider {
	state: FourArmRecallIsNativeBoundedAndModelCallsAreMemoizedState,
	server: reinhardt::test::fixtures::server::TestServerGuard,
}
#[fixture]
async fn four_arm_recall_is_native_bounded_and_model_calls_are_memoized_provider(
	#[from(four_arm_recall_is_native_bounded_and_model_calls_are_memoized_state)]
	state: FourArmRecallIsNativeBoundedAndModelCallsAreMemoizedState,
	#[from(four_arm_recall_is_native_bounded_and_model_calls_are_memoized_router)]
	#[with(state.clone())]
	_router: std::sync::Arc<Router>,
	#[future(awt)]
	#[from(upstream::upstream)]
	#[with(_router.clone())]
	server: reinhardt::test::fixtures::server::TestServerGuard,
) -> FourArmRecallIsNativeBoundedAndModelCallsAreMemoizedProvider {
	FourArmRecallIsNativeBoundedAndModelCallsAreMemoizedProvider { state, server }
}

type InferenceInvalidation = (Store, Uuid);

#[derive(Clone)]
struct InitialMemoryReadsObeyCommitAndAuthorityBoundariesState {
	id: Uuid,
	invalidate: Arc<Mutex<Option<InferenceInvalidation>>>,
	reflect: bool,
	captured: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
}
#[fixture]
fn initial_memory_reads_obey_commit_and_authority_boundaries_state(
	#[default(false)] reflect: bool,
) -> InitialMemoryReadsObeyCommitAndAuthorityBoundariesState {
	InitialMemoryReadsObeyCommitAndAuthorityBoundariesState {
		id: Uuid::now_v7(),
		invalidate: Arc::new(Mutex::new(None)),
		reflect,
		captured: Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new())),
	}
}
#[fixture]
fn initial_memory_reads_obey_commit_and_authority_boundaries_router(
	#[from(initial_memory_reads_obey_commit_and_authority_boundaries_state)]
	state: InitialMemoryReadsObeyCommitAndAuthorityBoundariesState,
) -> std::sync::Arc<Router> {
	let id = state.id;
	let reflect = state.reflect;
	let captured = state.captured.clone();
	let received = captured.clone();
	let invalidate = state.invalidate.clone();
	std::sync::Arc::new({
		let model = reply(move |request: reinhardt::Request| {
			let input = request.json::<serde_json::Value>().unwrap();
			let received = received.clone();
			let invalidation = invalidate.lock().unwrap().take();
			async move {
				if let Some((store, run)) = invalidation {
					aidash_server::database::native::query(
						&Query::update()
							.table(Alias::new("run_leases"))
							.value(
								Alias::new("until"),
								chrono::Utc::now() - chrono::Duration::seconds(1),
							)
							.and_where(Expr::col("run_id").eq(Expr::value(run)))
							.to_string(PostgresQueryBuilder),
					)
					.execute(store.pool.in_scope(&TEST_FIXTURE))
					.await
					.unwrap();
				}
				// A reflection Model Call sends its own JSON payload. Run steps
				// provide the recalled context in Native envelopes.
				let reflection = input["messages"][1]["content"]
					.as_str()
					.and_then(|content| serde_json::from_str::<serde_json::Value>(content).ok())
					.filter(|payload| reflect && payload["context"].is_array());
				let context =
					reflection.unwrap_or_else(|| native_request::captured_context(&input));
				let mut calls = received.lock().unwrap();
				calls.push(context);
				let (name, arguments) = if calls.len() == 1 {
					(
						if reflect {
							"memory_reflect"
						} else {
							"memory_recall"
						},
						json!({"text":if reflect {"Reflection-only ancestor"} else {"東京 subway"},"time":null,"kinds":[],"max_tokens":8192}),
					)
				} else {
					(
						"memory_mutate",
						json!({"changes":[Change::Correct { id, expected_revision: 1, content: content("歩いて移動する。 Walk instead.") }]}),
					)
				};
				reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[{"id":format!("native-{}",calls.len()),"type":"function","function":{"name":name,"arguments":serde_json::to_string(&arguments).unwrap()}}]}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
			}
		});
		reinhardt::test::stub::StubRouter::new().route("/v1/chat/completions", http::Method::POST, model).route("/v1/embeddings", http::Method::POST, reply( |request: reinhardt::Request| {let input = request.json::<serde_json::Value>().unwrap();async move {
            reinhardt::Response::ok().with_json(&json!({"model":input["model"],"data":[{"index":0,"embedding":[1.,0.1,0.]}],"usage":{"prompt_tokens":1}})).unwrap()
        }})).into_server_router()
	})
}
struct InitialMemoryReadsObeyCommitAndAuthorityBoundariesProvider {
	state: InitialMemoryReadsObeyCommitAndAuthorityBoundariesState,
	server: reinhardt::test::fixtures::server::TestServerGuard,
}
#[fixture]
async fn initial_memory_reads_obey_commit_and_authority_boundaries_provider(
	#[default(false)] _reflect: bool,
	#[from(initial_memory_reads_obey_commit_and_authority_boundaries_state)]
	#[with(_reflect)]
	state: InitialMemoryReadsObeyCommitAndAuthorityBoundariesState,
	#[from(initial_memory_reads_obey_commit_and_authority_boundaries_router)]
	#[with(state.clone())]
	_router: std::sync::Arc<Router>,
	#[future(awt)]
	#[from(upstream::upstream)]
	#[with(_router.clone())]
	server: reinhardt::test::fixtures::server::TestServerGuard,
) -> InitialMemoryReadsObeyCommitAndAuthorityBoundariesProvider {
	InitialMemoryReadsObeyCommitAndAuthorityBoundariesProvider { state, server }
}

#[derive(Clone)]
struct LearningRejectsUncertainEffectsAndReadsCompleteCanonicalResultsState {
	captured: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
}
#[fixture]
fn learning_rejects_uncertain_effects_and_reads_complete_canonical_results_state()
-> LearningRejectsUncertainEffectsAndReadsCompleteCanonicalResultsState {
	LearningRejectsUncertainEffectsAndReadsCompleteCanonicalResultsState {
		captured: Arc::new(Mutex::new(Vec::<serde_json::Value>::new())),
	}
}
#[fixture]
fn learning_rejects_uncertain_effects_and_reads_complete_canonical_results_router(
	#[from(learning_rejects_uncertain_effects_and_reads_complete_canonical_results_state)]
	state: LearningRejectsUncertainEffectsAndReadsCompleteCanonicalResultsState,
) -> std::sync::Arc<Router> {
	let captured = state.captured.clone();
	let capture = captured.clone();
	std::sync::Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {let input = request.json::<serde_json::Value>().unwrap();
        let capture = capture.clone();
        async move {
            let input: serde_json::Value = serde_json::from_str(input["messages"][1]["content"].as_str().unwrap()).unwrap();
            let all: Vec<usize> = (0..input["evidence"].as_array().unwrap().len()).collect();
            let result = extraction::ExtractedFact { text: "Learned from a complete journal. 完全な記録からの候補。".into(), kind: extraction::ExtractedKind::Experience, learning: Learning::Fact, occurred: None, entities: vec![], evidence: all };
            let mut pending = result.clone();
            pending.learning = Learning::Procedure;
            pending.text = "Procedure from the same journal / 同じ記録に基づく手順".into();
            capture.lock().unwrap().push(input);
            reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":serde_json::to_string(&json!({"facts":[result,pending],"causal":[]})).unwrap()}}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
        }
    }))
.route("/v1/embeddings", http::Method::POST, reply(|request: reinhardt::Request| {let input = request.json::<serde_json::Value>().unwrap();async move {
        reinhardt::Response::ok().with_json(&json!({"model":input["model"],"data":[{"index":0,"embedding":[1.,0.1,0.]}],"usage":{"prompt_tokens":1}})).unwrap()
    }})).into_server_router())
}
struct LearningRejectsUncertainEffectsAndReadsCompleteCanonicalResultsProvider {
	state: LearningRejectsUncertainEffectsAndReadsCompleteCanonicalResultsState,
	server: reinhardt::test::fixtures::server::TestServerGuard,
}
#[fixture]
async fn learning_rejects_uncertain_effects_and_reads_complete_canonical_results_provider(
	#[from(learning_rejects_uncertain_effects_and_reads_complete_canonical_results_state)]
	state: LearningRejectsUncertainEffectsAndReadsCompleteCanonicalResultsState,
	#[from(learning_rejects_uncertain_effects_and_reads_complete_canonical_results_router)]
	#[with(state.clone())]
	_router: std::sync::Arc<Router>,
	#[future(awt)]
	#[from(upstream::upstream)]
	#[with(_router.clone())]
	server: reinhardt::test::fixtures::server::TestServerGuard,
) -> LearningRejectsUncertainEffectsAndReadsCompleteCanonicalResultsProvider {
	LearningRejectsUncertainEffectsAndReadsCompleteCanonicalResultsProvider { state, server }
}

struct RuntimeControls {
	client: reqwest::Client,
	notify: std::sync::Arc<tokio::sync::Notify>,
}
#[fixture]
fn runtime_notification() -> std::sync::Arc<tokio::sync::Notify> {
	std::sync::Arc::new(tokio::sync::Notify::new())
}
#[fixture]
fn runtime_controls(
	#[from(reinhardt::test::fixtures::http_client)] client: reqwest::Client,
	runtime_notification: std::sync::Arc<tokio::sync::Notify>,
) -> RuntimeControls {
	RuntimeControls {
		client,
		notify: runtime_notification,
	}
}

/// A Memory change whose call passed the entrance just before the Run's Subnode
/// ended is refused at the write: no Unit is added and the Run ends as
/// cancelled (#759).
#[rstest]
#[tokio::test]
async fn memory_mutate_after_the_subnode_ended_is_refused(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	runtime_controls: RuntimeControls,
) {
	let database = database.await;
	let (f, run, _) = memory_run(&database, bounds, runtime_controls).await;
	let unit = Uuid::now_v7();
	let units = async || -> i64 {
		sqlx::query_scalar("SELECT count(*) FROM memory_units WHERE id = $1")
			.bind(unit)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap()
	};
	let subnode = late_subnode::seed_subnode(&f, run.id, &["memory_mutate".to_owned()]).await;
	let end = late_subnode::EndFirst::begin(&f, subnode, run.id).await;
	late_subnode::stage(
		&f,
		run.id,
		"memory_mutate",
		json!({"changes":[Change::Add { id: unit, content: content("Remembered after the end") }]}),
		"late-call",
	)
	.await;

	// Act: the call is under way when the end commits.
	let worker = late_subnode::start_worker(&f);
	let waiting = end.until_a_call_waits(&f, &worker).await;
	end.commit().await;
	worker.await.unwrap();

	// Assert
	assert_eq!(units().await, 0, "no Memory may be written after the end");
	late_subnode::assert_waited_at_the_subnode_check(waiting);
	late_subnode::assert_cancelled(&late_subnode::run_to_its_end(&f, run.id).await);
}

#[path = "../../execution/tests/support/native_request.rs"]
mod native_request;

async fn memory_run(
	database: &DatabaseFixture,
	bounds: Bounds,
	runtime_controls: RuntimeControls,
) -> (
	aidash_server::federation::Federation,
	aidash_domain::Run,
	aidash_server::authorization::identity::SubjectIdentity,
) {
	use aidash_domain::{NewTask, qualified_agent};
	use aidash_server::{authorization::Authorization, config::Config, federation::Federation};

	// Arrange: a Run of an Agent that has a Memory provider, claimed through the
	// real admission.

	let (store, registry, thread) = setup_endpoint_flags_with_window(
		database,
		bounds,
		"http://127.0.0.1:1/v1",
		(false, false, false),
		65_536,
	)
	.await;
	let agent_ref = reference("a");
	let authorization = Authorization {
		pool: store.pool.clone(),
	};
	let owner = qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme"),
		&agent_ref.id,
		&agent_ref.version,
	);
	let policy = json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},owner:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]});
	authorization
		.replace(
			"acme",
			1,
			serde_json::from_value(policy).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	for id in ["m", "e", "a"] {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| { authorization
			.set_catalog(outside,
				"acme",
				&aidash_domain::nodes::NodeName::derived("acme"),
				&reference(id),
				0,
				true,
				"deployment_administrator",
			).await })).await
			// The fixture Subject may have approved it already.
			.ok();
	}
	let issued = authorization
		.issue_credential("acme", "alice", 3600, "deployment_administrator")
		.await
		.unwrap();
	let actor = authorization.authenticate(&issued.token).await.unwrap();
	let Actor::Subject(identity) = &actor else {
		panic!("subject fixture");
	};
	let participant = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: agent_ref.clone(),
		},
	)
	.await
	.unwrap();
	let task = store
		.create_task(
			&TEST_FIXTURE,
			thread,
			&NewTask {
				task_model: None,
				title: "Remember".into(),
				description: "Remember something".into(),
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
	memory::assign_participant(
		&store,
		&actor,
		thread,
		task.id,
		memory::AssignmentChange {
			task_revision: task.revision,
			expected: None,
			target: Some(memory::AssignedParticipant {
				participant_id: participant.id,
				participant_revision: participant.revision,
			}),
		},
	)
	.await
	.unwrap();
	let f = Federation {
		sandbox: Default::default(),
		registry,
		config: Config {
			smtp: None,
			scratch_policy: Default::default(),
			egress_prices: Default::default(),
			credential_max_seconds: 90 * 24 * 60 * 60,
			tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
				aidash_domain::offering::Offering::SelfHosted,
			),
			deployment: store.deployment.clone(),
			endpoint: "http://127.0.0.1:1".into(),
			database_url: database.url.clone(),
			nats_url: "nats://127.0.0.1:1".into(),

			web_dir: "web/dist".into(),
			lease_seconds: 30,
			demo_data: false,
			oidc: None,
			federation: true,
			deployment_key: None,
			sign_in: None,
			marketplace: aidash_server::config::marketplace::MarketplaceSettings {
				endpoint: None,
				connections: Vec::new(),
				poll_seconds: 60,
			},
			common_auth: None,
			common_issuers: None,
			tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
			preview: None,
			dashboard_origin: "http://localhost:3000".into(),
			transaction_seed_key: [7; 32],
			upload_expiry_seconds: 86_400,
		},
		store,
		client: runtime_controls.client,
		notify: runtime_controls.notify,
	};
	aidash_server::authorization::execution::claim(
		&f,
		identity,
		task.id,
		task.revision,
		&agent_ref,
	)
	.await
	.unwrap();
	let run = f.store.runs(&TEST_FIXTURE).await.unwrap().remove(0);

	(f, run, identity.clone())
}
#[path = "native_memory/memory_edit.rs"]
mod memory_edit;
