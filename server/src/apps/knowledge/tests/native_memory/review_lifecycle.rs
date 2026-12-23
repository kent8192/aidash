//! Bank admission and retirement regressions use canonical PostgreSQL boundaries.
use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::native;

async fn journal_proof(store: &Store, thread: Uuid) -> Evidence {
	journal_proof_with_bank(store, thread).await.0
}

/// A completed Run's one-entry Journal range, and the empty participant bank
/// of Agent "a" that recorded it.
pub(super) async fn journal_proof_with_bank(store: &Store, thread: Uuid) -> (Evidence, Bank) {
	let participant = memory::create_participant(
		store,
		&administrator(store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap();
	let (visibility, run) = super::policy_bounds::recorded_run(store, &participant.bank, &[]).await;
	assert!(super::policy_bounds::run_visible(&visibility, store, run).await);
	(journal_range(store, run).await, participant.bank)
}

/// The fixed policy of Built-in Memory (ADR 0126). The fixture's `bounds`
/// configure nothing now that a Tenant cannot register a memory provider.
pub(super) fn builtin_policy() -> aidash_domain::memory::Policy {
	use aidash_domain::registry::bindings::memory_defaults;
	let entry = memory_defaults::definition(memory_defaults::MEMORY_ID, memory_defaults::VERSION)
		.unwrap()
		.unwrap();
	serde_json::from_value::<aidash_domain::memory::ProviderConfig>(entry.config)
		.unwrap()
		.policy
}

#[rstest]
#[tokio::test]
async fn builtin_only_banks_do_not_prevent_initializing_a_recovery_ledger(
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
	memory::operate(
		&store,
		&administrator(&store).await,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider: reference("aidash.memory"),
			bank,
			action: memory::Action::ConfigureBank {
				expected_revision: 0,
			},
		},
	)
	.await
	.unwrap();
	let without_ledger = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		store.deployment.clone(),
	)
	.await
	.unwrap();
	let directory = tempfile::tempdir().unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::semantic::services::memory_recovery::initialize(
			outside,
			&without_ledger,
			directory.path().to_owned(),
		)
		.await
	}))
	.await
	.unwrap();
}

#[rstest]
#[tokio::test]
async fn journal_evidence_requires_current_run_read_authority(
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
	let bank = participant.bank;
	let (_, run) = super::policy_bounds::recorded_run(&store, &bank, &[]).await;
	let event = json!({"source":"journal fixture"});
	let digest = aidash_domain::registry::rules::digest(&event);
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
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
	let actor = administrator(&store).await;
	let mut fact = content("Journal-supported fact");
	fact.evidence = vec![Evidence::JournalRange {
		run_id: run,
		from_seq: 1,
		through_seq: 1,
	}];
	let id = Uuid::now_v7();
	memory::mutate(
		&store,
		&actor,
		mutation(&bank, Change::Add { id, content: fact }),
	)
	.await
	.unwrap();
	let read = || memory::ReadBank {
		provider: builtin_memory(),
		bank: bank.clone(),
	};
	assert!(
		memory::list(&store, &actor, read())
			.await
			.unwrap()
			.iter()
			.any(|unit| unit.id == id)
	);
	aidash_server::authorization::Authorization { pool: store.pool.clone() }.replace("acme", 2,
		serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"}},"policies":[
			{"id":"read","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
			{"id":"hide-runs","effect":"deny","subjects":{"any":true},"actions":["run.read"],"resources":{"kinds":["*"]}}
		]})).unwrap(), "deployment_administrator").await.unwrap();
	assert!(
		memory::list(&store, &actor, read())
			.await
			.unwrap()
			.is_empty()
	);
}

#[rstest]
#[tokio::test]
async fn builtin_evicts_oldest_units_when_the_live_cap_is_reached(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let proof = journal_proof(&store, thread).await;
	let bank = Bank {
		home: aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
			.to_string(),
		tenant: "acme".into(),
		thread,
		participant: None,
	};
	let provider = reference("aidash.memory");
	let actor = administrator(&store).await;
	memory::operate(
		&store,
		&actor,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider: provider.clone(),
			bank: bank.clone(),
			action: memory::Action::ConfigureBank {
				expected_revision: 0,
			},
		},
	)
	.await
	.unwrap();
	let ids: Vec<_> = (0..65).map(|_| Uuid::now_v7()).collect();
	for chunk in ids[..64].chunks(32) {
		memory::mutate(
			&store,
			&actor,
			Mutation {
				operation_id: Uuid::now_v7(),
				provider: provider.clone(),
				bank: bank.clone(),
				changes: chunk
					.iter()
					.map(|id| {
						let mut fact = content(&format!("Fact {id}"));
						fact.evidence = vec![proof.clone()];
						Change::Add {
							id: *id,
							content: fact,
						}
					})
					.collect(),
			},
		)
		.await
		.unwrap();
	}
	let oldest: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("deleted").eq(false))
			.order_by(Alias::new("updated_at"), reinhardt::query::Order::Asc)
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	memory::mutate(
		&store,
		&actor,
		Mutation {
			operation_id: Uuid::now_v7(),
			provider: provider.clone(),
			bank: bank.clone(),
			changes: vec![Change::Add {
				id: ids[64],
				content: {
					let mut fact = content("newest fact");
					fact.evidence = vec![proof.clone()];
					fact
				},
			}],
		},
	)
	.await
	.unwrap();
	let units = memory::list(
		&store,
		&actor,
		memory::ReadBank {
			provider: provider.clone(),
			bank: bank.clone(),
		},
	)
	.await
	.unwrap();
	assert_eq!(units.len(), 64);
	assert!(units.iter().any(|unit| unit.id == ids[64]));
	assert!(!units.iter().any(|unit| unit.id == oldest));
	let recall = memory::operate(
		&store,
		&actor,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider,
			bank,
			action: memory::Action::Recall {
				query: RecallQuery {
					text: "newest".into(),
					time: None,
					kinds: vec![],
					max_tokens: 8192,
				},
			},
		},
	)
	.await
	.unwrap();
	let memory::Outcome::Recall(Recall::Ready { units }) = recall else {
		panic!("expected recall at capacity")
	};
	assert!(units.iter().any(|unit| unit.id == ids[64]));
}

#[rstest]
#[tokio::test]
async fn builtin_eviction_keeps_the_oldest_unit_when_the_new_unit_rests_on_it(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	// Arrange: a full built-in bank of 64 live Units.
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let proof = journal_proof(&store, thread).await;
	let bank = Bank {
		home: aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
			.to_string(),
		tenant: "acme".into(),
		thread,
		participant: None,
	};
	let provider = reference("aidash.memory");
	let actor = administrator(&store).await;
	memory::operate(
		&store,
		&actor,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider: provider.clone(),
			bank: bank.clone(),
			action: memory::Action::ConfigureBank {
				expected_revision: 0,
			},
		},
	)
	.await
	.unwrap();
	let ids: Vec<_> = (0..65).map(|_| Uuid::now_v7()).collect();
	for chunk in ids[..64].chunks(32) {
		memory::mutate(
			&store,
			&actor,
			Mutation {
				operation_id: Uuid::now_v7(),
				provider: provider.clone(),
				bank: bank.clone(),
				changes: chunk
					.iter()
					.map(|id| {
						let mut fact = content(&format!("Fact {id}"));
						fact.evidence = vec![proof.clone()];
						Change::Add {
							id: *id,
							content: fact,
						}
					})
					.collect(),
			},
		)
		.await
		.unwrap();
	}
	let eviction_order: Vec<Uuid> = native::query(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("deleted").eq(false))
			.order_by(Alias::new("updated_at"), reinhardt::query::Order::Asc)
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.limit(2)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap()
	.iter()
	.map(|row| row.try_get("id").unwrap())
	.collect();
	let (oldest, next_oldest) = (eviction_order[0], eviction_order[1]);

	// Act: add a Unit supported by the oldest Unit, the first eviction candidate.
	let added = memory::mutate(
		&store,
		&actor,
		Mutation {
			operation_id: Uuid::now_v7(),
			provider: provider.clone(),
			bank: bank.clone(),
			changes: vec![Change::Add {
				id: ids[64],
				content: {
					let mut fact = content("fact resting on the oldest unit");
					fact.evidence = vec![
						proof.clone(),
						Evidence::Unit {
							bank: bank.clone(),
							id: oldest,
							revision: 1,
						},
					];
					fact
				},
			}],
		},
	)
	.await;

	// Assert: the addition is admitted and an unrelated Unit is evicted instead.
	assert!(added.is_ok(), "{added:?}");
	let units = memory::list(&store, &actor, memory::ReadBank { provider, bank })
		.await
		.unwrap();
	assert_eq!(units.len(), 64);
	assert!(units.iter().any(|unit| unit.id == ids[64] && !unit.stale));
	assert!(units.iter().any(|unit| unit.id == oldest));
	assert!(!units.iter().any(|unit| unit.id == next_oldest));
}

#[rstest]
#[tokio::test]
async fn builtin_keyword_bank_serves_without_a_recovery_ledger(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let proof = journal_proof(&store, thread).await;
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	for table in ["semantic_collections", "semantic_indexes"] {
		native::query(
			&Query::delete()
				.from_table(Alias::new(table))
				.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();
	let bank = Bank {
		home: aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), "acme")
			.to_string(),
		tenant: "acme".into(),
		thread,
		participant: None,
	};
	let provider = reference("aidash.memory");
	let actor = administrator(&store).await;
	// A fresh Store has no attached recovery ledger, as on the default deployment.
	let without_ledger = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		store.deployment.clone(),
	)
	.await
	.unwrap();
	memory::operate(
		&without_ledger,
		&actor,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider: provider.clone(),
			bank: bank.clone(),
			action: memory::Action::ConfigureBank {
				expected_revision: 0,
			},
		},
	)
	.await
	.unwrap();
	let id = Uuid::now_v7();
	memory::mutate(
		&without_ledger,
		&actor,
		Mutation {
			operation_id: Uuid::now_v7(),
			provider: provider.clone(),
			bank: bank.clone(),
			changes: vec![Change::Add {
				id,
				content: {
					let mut fact = content("Mercury launch details");
					fact.evidence = vec![proof.clone()];
					fact
				},
			}],
		},
	)
	.await
	.unwrap();
	let Evidence::JournalRange { run_id, .. } = proof else {
		unreachable!()
	};
	let mut tx = without_ledger.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::delete()
			.from_table(Alias::new("run_context_events"))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let outcome = memory::operate(
		&without_ledger,
		&actor,
		memory::Operation {
			operation_id: Uuid::now_v7(),
			provider,
			bank,
			action: memory::Action::Recall {
				query: RecallQuery {
					text: "Mercury".into(),
					time: None,
					kinds: vec![],
					max_tokens: 8192,
				},
			},
		},
	)
	.await
	.unwrap();
	let memory::Outcome::Recall(Recall::Ready { units }) = outcome else {
		panic!("expected keyword recall")
	};
	assert_eq!(
		units.iter().map(|unit| unit.id).collect::<Vec<_>>(),
		vec![id]
	);
}

#[rstest]
#[tokio::test]
#[ignore = "#1270: #928 decision 11 refuses this person deletion before any purge job exists"]
async fn purge_pages_reader_and_publication_journals_beyond_graph_capacity(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	use aidash_domain::NewTask;
	// Purge pages its journals by the bank's graph visit bound, which Built-in
	// Memory fixes (ADR 0126). Its bank also evicts above 64 live Units, so
	// only every fourth reader, including each page's first and the last one,
	// leaves a Unit that quotes it.
	let page = builtin_policy().bounds.max_graph_visits;
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = memory::create_participant(
		&store,
		&administrator(&store).await,
		thread,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let mut units = Vec::new();
	for text in [
		"Withdrawn body",
		"Independent corrected publication",
		"Independent corrected Run",
	] {
		units.extend(
			memory::mutate(
				&store,
				&administrator(&store).await,
				mutation(
					&bank,
					Change::Add {
						id: Uuid::now_v7(),
						content: content(text),
					},
				),
			)
			.await
			.unwrap(),
		);
	}
	let bank_id: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("bank_id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").eq(Expr::value(units[0].id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	let mut last_publication = Uuid::nil();
	let mut last_run = Uuid::nil();
	let mut quoting = 0;
	for ordinal in 0..(2 * page + 1) {
		let task = store
			.create_task(
				&TEST_FIXTURE,
				thread,
				&NewTask {
					task_model: None,
					title: format!("Memory reader {ordinal}"),
					description: "Retained journal fixture".into(),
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
		last_publication = Uuid::now_v7();
		last_run = Uuid::now_v7();
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_fresh_row(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			aidash_server::database::lock_order::LockKey::Uuid(last_run),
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
							"tenant",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(last_run))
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
							.expr(Expr::value("acme"))
							.to_owned(),
					);
			},
		)
		.await
		.unwrap();
		for query in [
			Query::insert()
				.into_table(Alias::new("memory_run_reads"))
				.columns(["run_id", "unit_id", "revision", "tenant"].map(Alias::new))
				.from_subquery(
					Query::select()
						.expr(Expr::value(last_run))
						.expr(Expr::value(units[0].id))
						.expr(Expr::value(1_i64))
						.expr(Expr::value("acme"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
			Query::insert()
				.into_table(Alias::new("memory_publications"))
				.columns(
					[
						"id",
						"bank_id",
						"source_id",
						"source_revision",
						"revision",
						"authority",
						"deleted",
						"created_at",
						"tenant",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(last_publication))
						.expr(Expr::value(bank_id))
						.expr(Expr::value(units[0].id))
						.expr(Expr::value(1_i64))
						.expr(Expr::value(1_i64))
						.expr(Expr::value(json!({"kind":"deployment_administrator"})))
						.expr(Expr::value(false))
						.expr(Expr::value(chrono::Utc::now()))
						.expr(Expr::value("acme"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		] {
			native::query(&query).execute(&mut *tx).await.unwrap();
		}
		tx.commit().await.unwrap();
		if !ordinal.is_multiple_of(4) {
			continue;
		}
		quoting += 1;
		let quoted = memory::mutate(
			&store,
			&administrator(&store).await,
			mutation(
				&bank,
				Change::Add {
					id: Uuid::now_v7(),
					content: content(&format!("Independent current body {ordinal}")),
				},
			),
		)
		.await
		.unwrap()
		.remove(0);
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		native::query(
			&Query::update()
				.table(Alias::new("memory_history"))
				.value(
					Alias::new("evidence"),
					json!([Evidence::Run {
						id: last_run,
						revision: 1,
						digest: "historic".into()
					}]),
				)
				.and_where(Expr::col("unit_id").eq(Expr::value(quoted.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	// Independently corrected current bodies no longer quote the source. Their
	// historical evidence lies past two journal pages and still must be erased.
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	for (unit, proof) in [
		(
			&units[1],
			Evidence::Publication {
				id: last_publication,
				revision: 1,
			},
		),
		(
			&units[2],
			Evidence::Run {
				id: last_run,
				revision: 1,
				digest: "historic".into(),
			},
		),
	] {
		native::query(
			&Query::update()
				.table(Alias::new("memory_history"))
				.value(Alias::new("evidence"), json!([proof]))
				.and_where(Expr::col("unit_id").eq(Expr::value(unit.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Delete {
				id: units[0].id,
				expected_revision: 1,
			},
		),
	)
	.await
	.unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("memory_purge_jobs"))
			.value(
				Alias::new("purge_after"),
				chrono::Utc::now() - chrono::Duration::seconds(1),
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
	let state: String = native::query_scalar(
		&Query::select()
			.column(Alias::new("state"))
			.from(Alias::new("memory_purge_jobs"))
			.and_where(Expr::col("unit_id").eq(Expr::value(units[0].id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(
		state, "purged",
		"unbounded usage fanout must not exhaust purge retries"
	);
	let histories: i64 = native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(
				Expr::col(reinhardt::query::ColumnRef::Asterisk).into(),
			))
			.from(Alias::new("memory_history"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(
		histories, 0,
		"quotations on later journal pages must be erased"
	);
	let remaining = memory::list(
		&store,
		&administrator(&store).await,
		memory::ReadBank {
			bank,
			provider: builtin_memory(),
		},
	)
	.await
	.unwrap();
	assert_eq!(
		remaining.len(),
		2 + quoting,
		"every Unit but the purged one remains"
	);
	assert!(remaining.iter().all(|unit| !unit.content.text.is_empty()));
}
