//! Review regressions exercise real admission, recovery, retention, and Run reads.
use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::native;

/// A time past Built-in Memory's fixed candidate retention (ADR 0126).
fn past_candidate_retention() -> chrono::DateTime<chrono::Utc> {
	let days = super::review_lifecycle::builtin_policy()
		.retention
		.candidate_days;
	chrono::Utc::now() - chrono::Duration::days(i64::from(days) + 1)
}

#[rstest]
#[case("thread")]
#[case("settings")]
#[tokio::test]
async fn retention_skips_a_full_busy_page_and_retries_after_release(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] busy: &str,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let mut candidates = Vec::new();
	for _ in 0..32 {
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
		candidates.push(review_delivery::candidate(&store, &bank).await);
	}
	let later_thread = store
		.create_thread(
			&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
			"deployment_administrator",
			"Later bank",
		)
		.await
		.unwrap();
	let index =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::semantic::service::get_index(
				outside,
				&store,
				&administrator(&store).await,
				thread,
			)
			.await
		}))
		.await
		.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::semantic::service::configure(
			outside,
			&store,
			&administrator(&store).await,
			later_thread.id,
			aidash_server::semantic::ConfigureIndex {
				expected_revision: 0,
				acknowledge_memory_embeddings: false,
				spec: serde_json::from_value(index.spec).unwrap(),
			},
		)
		.await
	}))
	.await
	.unwrap();
	let later_bank = memory::create_participant(
		&store,
		&administrator(&store).await,
		later_thread.id,
		memory::CreateParticipant {
			agent: reference("a"),
		},
	)
	.await
	.unwrap()
	.bank;
	let later = review_delivery::candidate(&store, &later_bank).await;
	let old = past_candidate_retention();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("memory_candidates"))
			.value(Alias::new("created_at"), old)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_update_for(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::MemoryBankSettings,
		vec![aidash_server::database::lock_order::LockKey::All],
		false,
		|update| {
			update.value(Alias::new("next_maintenance"), old);
		},
	)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_update_for(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::MemoryBankSettings,
		vec![aidash_server::database::lock_order::LockKey::All],
		false,
		|update| {
			update
				.value(
					Alias::new("next_maintenance"),
					old + chrono::Duration::days(1),
				)
				.and_where(
					Expr::col("bank_id").in_subquery(
						Query::select()
							.column(Alias::new("id"))
							.from(Alias::new("memory_banks"))
							.and_where(Expr::col("thread_id").eq(Expr::value(later_thread.id)))
							.to_owned(),
					),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut reader = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	if busy == "thread" {
		let mut locked = Query::select();
		locked
			.column(Alias::new("id"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(thread)));
		aidash_server::database::lock_order::query_all(
			reader.as_mut(),
			aidash_server::database::lock_order::LockResource::Threads,
			vec![aidash_server::database::lock_order::LockKey::Uuid(thread)],
			aidash_server::database::lock_order::LockMode::Share,
			None,
			locked,
			None,
			None,
		)
		.await
		.unwrap();
	} else {
		let mut locked = Query::select();
		locked
			.column(Alias::new("bank_id"))
			.from(Alias::new("memory_bank_settings"))
			.and_where(
				Expr::col("bank_id").in_subquery(
					Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("memory_banks"))
						.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
						.to_owned(),
				),
			);
		aidash_server::database::lock_order::query_all(
			reader.as_mut(),
			aidash_server::database::lock_order::LockResource::MemoryBankSettings,
			vec![aidash_server::database::lock_order::LockKey::All],
			aidash_server::database::lock_order::LockMode::Share,
			None,
			locked,
			None,
			None,
		)
		.await
		.unwrap();
	}
	tokio::time::timeout(
		std::time::Duration::from_secs(5),
		aidash_server::semantic::worker::sweep(&store),
	)
	.await
	.expect("maintenance must skip the full busy page without waiting")
	.unwrap();
	async fn disposition(store: &Store, id: Uuid) -> (String, String) {
		let row = native::query(
			&Query::select()
				.columns(["text", "state"].map(Alias::new))
				.from(Alias::new("memory_candidates"))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		(row.try_get("text").unwrap(), row.try_get("state").unwrap())
	}
	assert_eq!(
		disposition(&store, later).await,
		(String::new(), "invalidated".into()),
		"an unlocked later bank must not starve behind 32 busy banks"
	);
	for id in &candidates {
		assert_eq!(
			disposition(&store, *id).await,
			("Candidate to review".into(), "pending".into())
		);
	}
	reader.rollback().await.unwrap();
	aidash_server::semantic::worker::sweep(&store)
		.await
		.unwrap();
	for id in candidates {
		assert_eq!(
			disposition(&store, id).await,
			(String::new(), "invalidated".into())
		);
	}
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn candidate_expiry_erases_occurrence_dates_without_repeating_cas(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] previously_cleared: bool,
) {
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
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: Uuid::now_v7(),
				content: content("Initialize pinned bank policy"),
			},
		),
	)
	.await
	.unwrap();
	let bank_id: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_banks"))
			.and_where(Expr::col("participant_id").eq(Expr::value(bank.participant.unwrap())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	let candidate = Uuid::now_v7();
	let old = past_candidate_retention();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::insert()
			.into_table(Alias::new("memory_candidates"))
			.columns(
				[
					"id",
					"bank_id",
					"revision",
					"run",
					"text",
					"kind",
					"learning",
					"verification",
					"occurred_start",
					"occurred_end",
					"entities",
					"evidence",
					"links",
					"state",
					"created_at",
					"updated_at",
					"mental_model",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(candidate))
					.expr(Expr::value(bank_id))
					.expr(Expr::value(1_i64))
					.expr(Expr::value(json!(Evidence::Run {
						id: Uuid::now_v7(),
						revision: 1,
						digest: "fixture".into()
					})))
					.expr(Expr::value(if previously_cleared {
						""
					} else {
						"Private event description"
					}))
					.expr(Expr::value("world"))
					.expr(Expr::value("fact"))
					.expr(Expr::value("unverified"))
					.expr(Expr::value(old))
					.expr(Expr::value(old + chrono::Duration::hours(1)))
					.expr(Expr::value(json!([])))
					.expr(Expr::value(json!([])))
					.expr(Expr::value(json!([])))
					.expr(Expr::value("pending"))
					.expr(Expr::value(old))
					.expr(Expr::value(old))
					.expr(Expr::value(Some(
						json!({"question":"private occurrence", "automatic_refresh":false}),
					)))
					.expr(Expr::value("acme"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	for _ in 0..2 {
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::MemoryBankSettings,
			vec![aidash_server::database::lock_order::LockKey::All],
			false,
			|update| {
				update.value(Alias::new("next_maintenance"), old);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		aidash_server::semantic::worker::sweep(&store)
			.await
			.unwrap();
		let row = native::query(
			&Query::select()
				.columns(
					[
						"text",
						"occurred_start",
						"occurred_end",
						"mental_model",
						"entities",
						"evidence",
						"links",
						"state",
						"revision",
					]
					.map(Alias::new),
				)
				.from(Alias::new("memory_candidates"))
				.and_where(Expr::col("id").eq(Expr::value(candidate)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(store.pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
		assert_eq!(row.try_get::<String>("text").unwrap(), "");
		assert_eq!(
			row.try_get::<Option<chrono::DateTime<chrono::Utc>>>("occurred_start")
				.unwrap(),
			None
		);
		assert_eq!(
			row.try_get::<Option<chrono::DateTime<chrono::Utc>>>("occurred_end")
				.unwrap(),
			None
		);
		assert_eq!(
			row.try_get::<Option<serde_json::Value>>("mental_model")
				.unwrap(),
			None
		);
		for field in ["entities", "evidence", "links"] {
			assert_eq!(row.try_get::<serde_json::Value>(field).unwrap(), json!([]));
		}
		assert_eq!(row.try_get::<String>("state").unwrap(), "invalidated");
		assert_eq!(
			row.try_get::<i64>("revision").unwrap(),
			2,
			"expiry preserves a content-free disposition and advances CAS once"
		);
	}
}

#[rstest]
#[case(Kind::World)]
#[case(Kind::Experience)]
#[tokio::test]
async fn stale_ordinary_dependents_retire_without_ttl_and_release_live_capacity(
	#[future] database: DatabaseFixture,
	mut bounds: Bounds,
	#[case] kind: Kind,
) {
	bounds.max_units = 2;
	bounds.max_candidates = 2;
	bounds.max_results = 2;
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
	let root = memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: Uuid::now_v7(),
				content: content("Original source"),
			},
		),
	)
	.await
	.unwrap()
	.remove(0);
	let mut dependent = content("Obsolete supported conclusion");
	dependent.kind = kind;
	dependent.evidence = vec![root.evidence()];
	let dependent = memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: Uuid::now_v7(),
				content: dependent,
			},
		),
	)
	.await
	.unwrap()
	.remove(0);
	memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Correct {
				id: root.id,
				expected_revision: 1,
				content: content("Corrected source"),
			},
		),
	)
	.await
	.unwrap();
	aidash_server::semantic::worker::sweep(&store)
		.await
		.unwrap();
	let row = native::query(
		&Query::select()
			.columns(["deleted", "text"].map(Alias::new))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("id").eq(Expr::value(dependent.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert!(row.try_get::<bool>("deleted").unwrap());
	assert_eq!(row.try_get::<String>("text").unwrap(), "");
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("memory_purge_jobs"))
			.value(
				Alias::new("purge_after"),
				chrono::Utc::now() - chrono::Duration::seconds(1),
			)
			.and_where(Expr::col("unit_id").eq(Expr::value(dependent.id)))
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
			.and_where(Expr::col("unit_id").eq(Expr::value(dependent.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	assert_eq!(state, "purged");
	let replaced = memory::mutate(
		&store,
		&administrator(&store).await,
		mutation(
			&bank,
			Change::Add {
				id: Uuid::now_v7(),
				content: content("New current knowledge"),
			},
		),
	)
	.await
	.unwrap();
	assert_eq!(replaced.len(), 1);
	assert_eq!(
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
		.len(),
		2
	);
}
