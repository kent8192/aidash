//! Exercise the sole production read writer in a real database, including a
//! deliberately broad fixture scope so RLS cannot hide a missing Tenant filter.
use super::super::fixture::{bounds, builtin_memory, content, reference, setup};
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::{
	memory::{Bank, Unit},
	semantic::remote::{NativeBank, NativeRecall, NativeRequest, Provider},
};
use rstest::rstest;

#[rstest]
#[case::missing_source("missing")]
#[case::cross_tenant_source("foreign")]
#[case::historical_revision("history")]
#[tokio::test]
async fn node_purge_source_record_retains_tenant_existence_and_historical_revision(
	#[future] database: DatabaseFixture,
	bounds: aidash_domain::memory::Bounds,
	#[case] scenario: &str,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let pool = store.pool.fixture_driver();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let bank_id = Uuid::new_v4();
	let bank = Bank {
		home: store
			.deployment
			.node(aidash_domain::nodes::NodeName::parse(&node).unwrap())
			.to_string(),
		tenant: "acme".into(),
		thread,
		participant: None,
	};
	let mut setup_tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	crate::database::lock_order::execute_fresh_row(
		setup_tx.as_mut(),
		crate::database::lock_order::LockResource::MemoryBanks,
		crate::database::lock_order::LockKey::Uuid(bank_id),
		None,
		|insert| {
			insert
				.columns(["id", "tenant", "home", "thread_id", "revision"].map(Alias::new))
				.from_subquery(
					Query::select()
						.expr(Expr::value(bank_id))
						.expr(Expr::value("acme"))
						.expr(Expr::value(&bank.home))
						.expr(Expr::value(thread))
						.expr(Expr::value(1_i64))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	setup_tx.commit().await.unwrap();
	let unit_id = Uuid::new_v4();
	let mut source_bank = bank_id;
	if scenario == "foreign" {
		let foreign = aidash_domain::nodes::NodeName::derived("other").to_string();
		let other_thread = Uuid::new_v4();
		sqlx::query("INSERT INTO tenants (name,personal,created_at,created_by_kind) VALUES ('other',false,clock_timestamp(),'deployment_administrator')").execute(pool).await.unwrap();
		sqlx::query(
			"INSERT INTO node_names (name,tenant,created_at) VALUES ($1,'other',clock_timestamp())",
		)
		.bind(&foreign)
		.execute(pool)
		.await
		.unwrap();
		sqlx::query("INSERT INTO nodes (name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,'other','Other',true,clock_timestamp(),'deployment_administrator')").bind(&foreign).execute(pool).await.unwrap();
		let scratch = crate::apps::execution::test_database::fixture_scratch_space(
			pool, "other", &foreign, "reader",
		)
		.await;
		let mut other_tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		crate::database::lock_order::execute_fresh_row(
			other_tx.as_mut(),
			crate::database::lock_order::LockResource::Threads,
			crate::database::lock_order::LockKey::Uuid(other_thread),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"node",
							"title",
							"revision",
							"scratch_space_id",
							"created_by",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(other_thread))
							.expr(Expr::value("other"))
							.expr(Expr::value(&foreign))
							.expr(Expr::value("Other"))
							.expr(Expr::value(1_i64))
							.expr(Expr::value(scratch))
							.expr(Expr::value("reader"))
							.to_owned(),
					);
			},
		)
		.await
		.unwrap();
		source_bank = Uuid::new_v4();
		crate::database::lock_order::execute_fresh_row(
			other_tx.as_mut(),
			crate::database::lock_order::LockResource::MemoryBanks,
			crate::database::lock_order::LockKey::Uuid(source_bank),
			None,
			|insert| {
				insert
					.columns(["id", "tenant", "home", "thread_id", "revision"].map(Alias::new))
					.from_subquery(
						Query::select()
							.expr(Expr::value(source_bank))
							.expr(Expr::value("other"))
							.expr(Expr::value(&bank.home))
							.expr(Expr::value(other_thread))
							.expr(Expr::value(1_i64))
							.to_owned(),
					);
			},
		)
		.await
		.unwrap();
		other_tx.commit().await.unwrap();
	}
	if scenario != "missing" {
		let tenant = if scenario == "foreign" {
			"other"
		} else {
			"acme"
		};
		let mut unit_tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		crate::database::lock_order::execute_fresh_row(
			unit_tx.as_mut(),
			crate::database::lock_order::LockResource::MemoryUnits,
			crate::database::lock_order::LockKey::Uuid(unit_id),
			None,
			|insert| {
				insert
					.columns(
						[
							"id",
							"tenant",
							"bank_id",
							"revision",
							"text",
							"kind",
							"learning",
							"verification",
							"entities",
							"evidence",
							"links",
							"learned_at",
							"updated_at",
							"deleted",
							"stale",
						]
						.map(Alias::new),
					)
					.from_subquery(
						Query::select()
							.expr(Expr::value(unit_id))
							.expr(Expr::value(tenant))
							.expr(Expr::value(source_bank))
							.expr(Expr::value(2_i64))
							.expr(Expr::value("body"))
							.expr(Expr::value("world"))
							.expr(Expr::value("fact"))
							.expr(Expr::value("unverified"))
							.expr(Expr::cust("'[]'::jsonb"))
							.expr(Expr::cust("'[]'::jsonb"))
							.expr(Expr::cust("'[]'::jsonb"))
							.expr(Expr::cust("clock_timestamp()"))
							.expr(Expr::cust("clock_timestamp()"))
							.expr(Expr::value(false))
							.expr(Expr::value(false))
							.to_owned(),
					);
			},
		)
		.await
		.unwrap();
		unit_tx.commit().await.unwrap();
	}
	let credential = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_credentials (id,tenant,subject,token_hash,created_at,expires_at,issued_by) VALUES ($1,'acme','reader',$2,clock_timestamp(),clock_timestamp()+interval '1 day','fixture')").bind(credential).bind(vec![1u8;32]).execute(pool).await.unwrap();
	let task = Uuid::new_v4();
	let mut task_tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	crate::database::lock_order::execute_fresh_row(
		task_tx.as_mut(),
		crate::database::lock_order::LockResource::Tasks,
		crate::database::lock_order::LockKey::Uuid(task),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"title",
						"description",
						"status",
						"revision",
						"created_by",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(task))
						.expr(Expr::value("acme"))
						.expr(Expr::value(thread))
						.expr(Expr::value("reader"))
						.expr(Expr::value("reader"))
						.expr(Expr::value("OPEN"))
						.expr(Expr::value(1_i64))
						.expr(Expr::value("reader"))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	task_tx.commit().await.unwrap();
	let grant = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_remote_grants (id,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic) VALUES ($1,'acme',$2,1,$3,$4,'aidash://peer',$5,'reader',ARRAY['reader'],'{}',clock_timestamp()+interval '1 day',false,'{\"mode\":\"disabled\"}')").bind(grant).bind(task).bind(thread).bind(node).bind(credential).execute(pool).await.unwrap();
	let provider = Provider {
		node_id: bank.home.clone(),
		entry: builtin_memory(),
		digest: "fixture".into(),
		configuration_digest: "fixture".into(),
	};
	let binding = NativeBinding {
		selection: NativeRequest {
			participant: Uuid::new_v4(),
			expected_revision: 1,
			provider: builtin_memory(),
		},
		generation: None,
		participant: aidash_domain::memory::Binding {
			bank: bank.clone(),
			participant_revision: 1,
			agent: reference("a"),
			provider: builtin_memory(),
		},
		agent: provider.clone(),
		banks: vec![NativeBank {
			bank: bank.clone(),
			provider,
			roles: vec![],
			max_context_tokens: 128,
			cache_max_age_seconds: 60,
			cache_max_attempts: 2,
		}],
	};
	let now = chrono::Utc::now();
	let context = NativeContext {
		banks: vec![NativeRecall {
			bank: bank.clone(),
			provider: builtin_memory(),
			recall: Recall::Ready {
				units: vec![Unit {
					id: unit_id,
					bank,
					revision: 1,
					content: content("historical body"),
					learned_at: now,
					updated_at: now,
					deleted: false,
					stale: false,
					deletion_marks: vec![],
				}],
			},
		}],
	};
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let result = record(&mut tx, grant, &binding, &context, 4).await;
	if scenario == "history" {
		result.unwrap();
		let mut probe = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let mut query = Query::select();
		query
			.column(Alias::new("id"))
			.from(Alias::new("memory_units"))
			.and_where(Expr::col("tenant").eq(Expr::value("acme")))
			.and_where(Expr::col("id").eq(Expr::value(unit_id)));
		let blocked = crate::database::lock_order::query_optional(
			probe.as_mut(),
			crate::database::lock_order::LockResource::MemoryUnits,
			vec![crate::database::lock_order::LockKey::Uuid(unit_id)],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			query,
			None,
		)
		.await
		.err()
		.expect("source KeyShare must block Update NOWAIT");
		assert!(
			blocked.has_database_code("55P03"),
			"source KeyShare lives until read INSERT commits: {blocked:?}"
		);
		probe.rollback().await.unwrap();
		tx.commit().await.unwrap();
		let mut del_tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		crate::database::lock_order::queries::execute_delete_for(
			del_tx.as_mut(),
			crate::database::lock_order::LockResource::MemoryUnits,
			vec![crate::database::lock_order::LockKey::Uuid(unit_id)],
			false,
			|delete| {
				delete
					.and_where(Expr::col("tenant").eq(Expr::value("acme")))
					.and_where(Expr::col("id").eq(Expr::value(unit_id)));
			},
		)
		.await
		.unwrap();
		del_tx.commit().await.unwrap();
		let revision: i64 =
			sqlx::query_scalar("SELECT revision FROM memory_remote_reads WHERE grant_id=$1")
				.bind(grant)
				.fetch_one(pool)
				.await
				.unwrap();
		assert_eq!(
			revision, 1,
			"read identity is historical evidence, not a current revision FK"
		);
	} else {
		assert!(
			matches!(result, Err(Error::RemoteSemantic(Failure::Invalidated))),
			"{result:?}"
		);
		tx.rollback().await.unwrap();
		let count: i64 =
			sqlx::query_scalar("SELECT count(*) FROM memory_remote_reads WHERE grant_id=$1")
				.bind(grant)
				.fetch_one(pool)
				.await
				.unwrap();
		assert_eq!(count, 0);
	}
}

/// The real Home journal completes an Entry-only reply, then the receiver
/// pauses before persistence. Source erasure must win over that late reply.
#[rstest]
#[case::unchanged_receiver_fence(false, false, None)]
#[case::completed_local_home(false, true, None)]
#[case::late_reply_after_source_invalidation(true, true, None)]
#[case::prepare_only_receiver(false, false, Some("PENDING"))]
#[case::cancelled_reply(false, false, Some("CANCELLED"))]
#[case::paused_reply(false, false, Some("PAUSED"))]
#[case::active_reply(false, false, Some("ACTIVE"))]
#[case::waiting_reply(false, false, Some("WAITING"))]
#[case::different_ready_reply(false, false, Some("READY"))]
#[tokio::test]
async fn node_purge_entry_only_cache_invalidation_fences_real_reply_persistence(
	#[future] database: DatabaseFixture,
	bounds: aidash_domain::memory::Bounds,
	#[case] invalidated: bool,
	#[case] advanced: bool,
	#[case] blocked_state: Option<&str>,
) {
	use aidash_application::{
		ports::semantic::remote_journal::JournalRepository, semantic::remote_journal as journal,
	};
	use aidash_domain::semantic::{
		remote::{Binding, Boundary, Operation, Receipt, SourceRead},
		results::{Match, SearchResult},
	};
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let pool = store.pool.fixture_driver();
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let home = store.deployment.node(node.clone()).to_string();
	let task = Uuid::new_v4();
	let run = Uuid::new_v4();
	let credential = Uuid::new_v4();
	let grant = Uuid::new_v4();
	sqlx::query("INSERT INTO authorization_credentials(id,tenant,subject,token_hash,created_at,expires_at,issued_by) VALUES ($1,'acme','reader',$2,clock_timestamp(),clock_timestamp()+interval '1 day','fixture')").bind(credential).bind(vec![9u8;32]).execute(pool).await.unwrap();
	let pending = aidash_domain::run_state::encode(
		&aidash_domain::run_state::RunState::Completed(aidash_domain::run_state::TerminalState {}),
		&aidash_domain::run_state::RecoveryState::default(),
	)
	.unwrap();
	let mut seed_tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	crate::database::lock_order::execute_fresh_row(
		seed_tx.as_mut(),
		crate::database::lock_order::LockResource::Tasks,
		crate::database::lock_order::LockKey::Uuid(task),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"title",
						"description",
						"status",
						"revision",
						"created_by",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(task))
						.expr(Expr::value("acme"))
						.expr(Expr::value(thread))
						.expr(Expr::value("reader"))
						.expr(Expr::value("reader"))
						.expr(Expr::value("COMPLETED"))
						.expr(Expr::value(1_i64))
						.expr(Expr::value("reader"))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	crate::database::lock_order::execute_fresh_row(
		seed_tx.as_mut(),
		crate::database::lock_order::LockResource::TaskExecutions,
		crate::database::lock_order::LockKey::Uuid(run),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"pending",
						"revision",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value("acme"))
						.expr(Expr::value(task))
						.expr(Expr::value(thread))
						.expr(Expr::value(node.as_str()))
						.expr(Expr::value(&home))
						.expr(Expr::value("a"))
						.expr(Expr::value("1.0.0"))
						.expr(Expr::value("COMPLETED"))
						.expr(Expr::value(pending))
						.expr(Expr::value(1_i64))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	seed_tx.commit().await.unwrap();
	sqlx::query("INSERT INTO authorization_remote_grants(id,tenant,task_id,task_revision,thread_id,node,node_id,credential_id,root_subject,subject_chain,inspection,expires_at,revoked,semantic) VALUES ($1,'acme',$2,1,$3,$4,'aidash://peer',$5,'reader',ARRAY['reader'],'{}',clock_timestamp()+interval '1 day',false,'{\"mode\":\"disabled\"}')").bind(grant).bind(task).bind(thread).bind(node.as_str()).bind(credential).execute(pool).await.unwrap();
	// A fixture Entry written as system work in the Tenant: knowledge is
	// Tenant content and a Deployment Administrator holds none (#484).
	let entry = crate::database::run_owner(crate::database::run_root(async |outside| {
		crate::apps::knowledge::repositories::access::Lease::scoped_within(
			outside,
			&store,
			&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
			async |lease| {
				aidash_application::semantic::mutations::put(
					&mut crate::bootstrap::semantic_entries_scope(lease),
					thread,
					crate::semantic::PutEntry {
						key: "source".into(),
						expected_revision: 0,
						source: aidash_domain::semantic::Source::Memory {
							text: "source body".into(),
						},
						agent: None,
						metadata: serde_json::json!({}),
					}
					.into(),
				)
				.await
				.map_err(crate::Error::from)
			},
		)
		.await
	}))
	.await
	.unwrap()
	.id;
	let binding = Binding::RequiredHome {
		home_lineage: vec![],
		execution_lineage: vec![],
		version: 1,
		index_revision: 1,
		index_digest: "fixture".into(),
		embedding: Box::new(Provider {
			node_id: home.clone(),
			entry: reference("e"),
			digest: "fixture".into(),
			configuration_digest: "fixture".into(),
		}),
		native: None,
	};
	let mut operation = Operation {
		id: Uuid::nil(),
		home_node: home.clone(),
		grant_id: grant,
		admission_id: run,
		boundary: Boundary {
			step: 0,
			input_sequence: 0,
			task_revision: 1,
			inputs_digest: "fixture".into(),
		},
		inputs: vec![],
		query: "source".into(),
		max_tokens: 2048,
		metadata: serde_json::json!({}),
	};
	operation.set_id().unwrap();
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let repository = crate::apps::knowledge::repositories::remote_journal::Repository {
		store: std::borrow::Cow::Borrowed(&store),
		scope: scope.clone(),
		deadline: None,
	};
	let prepared = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			journal::prepare(&repository, outside, &operation, &binding)
				.await
				.unwrap()
		},
	))
	.await;

	let receipt = Receipt {
		operation_id: operation.id,
		operation_digest: operation.digest().unwrap(),
		home_node: home,
		tenant: "acme".into(),
		thread_id: thread,
		grant_id: grant,
		admission_id: run,
		executor: "reader".into(),
		binding,
		retrieved_at: chrono::Utc::now(),
		query_truncated: false,
		candidate_digest: "fixture".into(),
		sources: vec![SourceRead {
			entry_id: entry,
			revision: 1,
			content_digest: crate::semantic::service::content_digest("source body"),
		}],
		result: SearchResult {
			thread_id: thread,
			index_revision: 1,
			model: "fixture".into(),
			model_version: "1".into(),
			matches: vec![Match {
				entry_id: entry,
				revision: 1,
				source: serde_json::json!({"text":"source body"}),
				agent: None,
				metadata: serde_json::json!({}),
				text: "source body".into(),
				score: 1.0,
			}],
			estimated_tokens: 16,
			truncated: false,
			unconfirmed: vec![],
		},
		memory: None,
		estimated_tokens: 16,
	};
	if blocked_state != Some("PENDING") {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				let aidash_domain::semantic::remote::journal::Claim::Attempt(attempt) =
					journal::claim(&repository, outside, operation.id)
						.await
						.unwrap()
				else {
					panic!("new operation requires attempt")
				};
				// The durable rows, not a missing receipt, say whether the attempt was sent.
		let durable = async || -> (String, String) {
			sqlx::query_as(
				"SELECT o.state,a.state FROM semantic_remote_operations o JOIN semantic_remote_attempts a ON a.id=o.attempt_id WHERE o.id=$1",
			)
			.bind(operation.id)
			.fetch_one(pool)
			.await
			.unwrap()
		};
		assert_eq!(durable().await.1, "RESERVING");
		journal::dispatched(&repository, outside, &attempt, &serde_json::json!([]))
			.await
			.unwrap();
		assert_eq!(durable().await.1, "DISPATCHED");
		// A lost commit reply makes the search save the same receipt again.
		for _ in 0..2 {
			repository
				.save(outside, &attempt, &receipt, "fixture")
					.await
					.unwrap();
			}
		assert_eq!(durable().await.0, "READY");
	},
		))
		.await;
	}

	let completed = repository.bound(operation.id).await.unwrap();
	if blocked_state != Some("PENDING") {
		// Expiring what an older attempt stored keeps this receipt.
		repository
			.expire_cached(operation.id, completed.fence - 1)
			.await
			.unwrap();
		assert_eq!(repository.bound(operation.id).await.unwrap().state, "READY");
		assert!(
			completed.fence > prepared.fence,
			"real Home claim advances shared fence"
		);
	}
	if let Some(state) = blocked_state.filter(|state| *state != "PENDING") {
		sqlx::query("UPDATE semantic_remote_operations SET state=$2,receipt=NULL,error='retries_exhausted' WHERE id=$1").bind(operation.id).bind(state).execute(pool).await.unwrap();
		let mut tx = store.pool.begin(&scope).await.unwrap();
		let error = crate::apps::identity::services::peer::semantic::persist_reply_in(
			&store,
			&mut tx,
			run,
			&operation,
			&receipt,
			completed.fence,
		)
		.await
		.unwrap_err();
		let expected = match state {
			"CANCELLED" => Failure::Authority,
			"PAUSED" => Failure::RetriesExhausted,
			"READY" => Failure::Invalidated,
			_ => Failure::Pending,
		};
		assert!(
			matches!(error,Error::RemoteSemantic(actual) if actual==expected),
			"state={state}"
		);
		tx.rollback().await.unwrap();
		let saved: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM semantic_remote_receipts WHERE operation_id=$1",
		)
		.bind(operation.id)
		.fetch_one(pool)
		.await
		.unwrap();
		assert_eq!(saved, 0, "refusal precedes body writes");
		return;
	}

	let expected = if advanced {
		prepared.fence
	} else {
		completed.fence
	};
	let mut tx = store.pool.begin(&scope).await.unwrap();
	crate::apps::identity::services::peer::semantic::persist_reply_in(
		&store, &mut tx, run, &operation, &receipt, expected,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	if invalidated {
		let mut tx = store.pool.begin(&scope).await.unwrap();
		erase_entry_receipts_in(&mut *tx, "acme", entry)
			.await
			.unwrap();
		// The real Entry writer creates points. Purge erases these owned children
		// before their Entry; reproduce that ordering without weakening the FK.
		let (sql, values) = Query::delete()
			.from_table(Alias::new("semantic_points"))
			.and_where(Expr::col("tenant").eq(Expr::value("acme")))
			.and_where(Expr::col("entry_id").eq(Expr::value(entry)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
			.await
			.unwrap();
		crate::database::native::query(
			&Query::delete()
				.from_table(Alias::new("semantic_entries"))
				.and_where(Expr::col("id").eq(Expr::value(entry)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		// INVALIDATED is not an authorized retry allowance. The real resume owner
		// refuses it, and the already received old reply remains unusable.
		let mut tx = store.pool.begin(&scope).await.unwrap();
		assert!(
			crate::apps::knowledge::services::remote::journal::resume_in(
				&store, &mut tx, grant, run, thread, "reader"
			)
			.await
			.is_err()
		);
		tx.rollback().await.unwrap();
		let mut tx = store.pool.begin(&scope).await.unwrap();
		assert!(matches!(
			crate::apps::identity::services::peer::semantic::persist_reply_in(
				&store, &mut tx, run, &operation, &receipt, expected
			)
			.await,
			Err(Error::RemoteSemantic(Failure::Invalidated))
		));
		tx.rollback().await.unwrap();
		let counts:(i64,i64,i64)=sqlx::query_as("SELECT (SELECT count(*) FROM semantic_remote_reads WHERE grant_id=$1 AND entry_id=$2),(SELECT count(*) FROM semantic_remote_receipts WHERE operation_id=$3),(SELECT count(*) FROM semantic_remote_operations WHERE id=$3 AND receipt IS NULL AND state='INVALIDATED')").bind(grant).bind(entry).bind(operation.id).fetch_one(pool).await.unwrap();
		assert_eq!(
			counts,
			(1, 0, 1),
			"content-free source evidence stays; both body caches are erased"
		);
	}
	let native_reads: i64 =
		sqlx::query_scalar("SELECT count(*) FROM memory_remote_reads WHERE grant_id=$1")
			.bind(grant)
			.fetch_one(pool)
			.await
			.unwrap();
	assert_eq!(
		native_reads, 0,
		"Entry-only control cannot pass through Unit invalidation"
	);
}
fn db_error(
	code: &str,
	kind: reinhardt::core::exception::DatabaseErrorKind,
	message: &str,
) -> Error {
	use reinhardt::core::exception::DatabaseError;
	Error::Framework(DatabaseError::new(kind, message).with_code(code).into())
}

fn fast_policy() -> SettlementPolicy {
	use std::time::Duration;
	SettlementPolicy {
		retry: crate::database::retry::Bounded {
			max_attempts: 4,
			first: Duration::from_millis(5),
			cap: Duration::from_millis(15),
			budget: Duration::from_millis(120),
		},
		lock_reserve: Duration::from_millis(10),
		max_lock_timeout: Duration::from_millis(50),
	}
}

#[tokio::test]
async fn erase_failure_classification_preserves_business_attempts_on_contention_and_08007() {
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};
	use std::time::Duration;

	assert!(
		SettlementDeadline::from_budget(Duration::ZERO)
			.remaining_lock_timeout()
			.is_none()
	);

	// Transient 55P03 and 40P01 recover within the single deadline pass.
	let attempts = AtomicU32::new(0);
	leased_settlement::retry_settlement(
		"remote_memory_erase_receiver",
		fast_policy(),
		|_deadline| {
			let attempt = attempts.fetch_add(1, Ordering::SeqCst);
			async move {
				match attempt {
					0 => Err(db_error(
						"55P03",
						DatabaseErrorKind::Timeout,
						"lock timeout",
					)),
					1 => Err(db_error(
						"40P01",
						DatabaseErrorKind::Transaction,
						"deadlock detected",
					)),
					_ => Ok(()),
				}
			}
		},
	)
	.await
	.unwrap();
	assert_eq!(attempts.load(Ordering::SeqCst), 3);

	// Sustained 55P03 defers cleanup without consuming business `attempts`.
	let contention = leased_settlement::retry_settlement(
		"remote_memory_erase_receiver",
		fast_policy(),
		|_deadline| async { Err::<(), _>(db_error("55P03", DatabaseErrorKind::Timeout, "busy")) },
	)
	.await
	.unwrap_err();
	assert_eq!(
		classify_erase_failure(&contention),
		EraseFailureAction::DeferWithoutConsumingAttempt {
			outcome: CommitOutcome::ConfirmedRollback,
			reason: RetentionReason::LeaseActiveWithoutRevocation,
		}
	);

	// Lost commit reply (08007) halts after 1 attempt without consuming `attempts`.
	let attempts = AtomicU32::new(0);
	let ambiguous = leased_settlement::retry_settlement(
		"remote_memory_erase_receiver",
		fast_policy(),
		|_deadline| {
			attempts.fetch_add(1, Ordering::SeqCst);
			async {
				Err::<(), _>(db_error(
					"08007",
					DatabaseErrorKind::Connection,
					"transaction resolution unknown",
				))
			}
		},
	)
	.await
	.unwrap_err();
	assert_eq!(attempts.load(Ordering::SeqCst), 1);
	assert_eq!(
		classify_erase_failure(&ambiguous),
		EraseFailureAction::DeferWithoutConsumingAttempt {
			outcome: CommitOutcome::UnknownLostReply,
			reason: RetentionReason::OutcomeUnknownAfterCrash,
		}
	);

	// Re-authorization or invalid-payload errors still consume an attempt.
	let forbidden = leased_settlement::retry_settlement(
		"remote_memory_erase_receiver",
		fast_policy(),
		|_deadline| async {
			Err::<(), _>(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))
		},
	)
	.await
	.unwrap_err();
	assert_eq!(
		classify_erase_failure(&forbidden),
		EraseFailureAction::ConsumeAttempt
	);
}

#[rstest]
#[tokio::test]
async fn record_with_deadline_refuses_expired_deadline_before_locking(
	#[future] database: DatabaseFixture,
	bounds: aidash_domain::memory::Bounds,
) {
	use std::time::Duration;

	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let bank = Bank {
		home: store
			.deployment
			.node(aidash_domain::nodes::NodeName::derived("acme"))
			.to_string(),
		tenant: "acme".into(),
		thread,
		participant: None,
	};
	let provider = aidash_domain::semantic::remote::Provider {
		node_id: bank.home.clone(),
		entry: builtin_memory(),
		digest: "fixture".into(),
		configuration_digest: "fixture".into(),
	};
	let binding = NativeBinding {
		selection: NativeRequest {
			participant: Uuid::new_v4(),
			expected_revision: 1,
			provider: builtin_memory(),
		},
		generation: None,
		participant: aidash_domain::memory::Binding {
			bank: bank.clone(),
			participant_revision: 1,
			agent: reference("a"),
			provider: builtin_memory(),
		},
		agent: provider.clone(),
		banks: vec![NativeBank {
			bank,
			provider,
			roles: vec![],
			max_context_tokens: 128,
			cache_max_age_seconds: 60,
			cache_max_attempts: 2,
		}],
	};
	let context = NativeContext { banks: vec![] };
	let expired = SettlementDeadline::from_budget(Duration::ZERO);
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let err = record_with_deadline(
		&mut tx,
		Uuid::new_v4(),
		&binding,
		&context,
		4,
		Some(&expired),
	)
	.await
	.unwrap_err();
	assert!(
		matches!(err, Error::SweepBusy("remote_memory_reads_record")),
		"{err:?}"
	);
	tx.rollback().await.unwrap();
}
