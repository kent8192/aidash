//! Run origins of the memory models, resolved after the caller's lease (#2144).
use super::*;
use crate::{
	apps::{
		execution::test_database::{DatabaseFixture, database},
		identity::{repositories::budgets::Charge, services::embedding_settings_command},
		knowledge::repositories::{
			fixture::{
				administrator, bounds, builtin_memory, completed_run, reference, setup,
				setup_endpoint,
			},
			native_memory::bank_id,
			paid::Replacement,
		},
	},
	authorization::{Authorization, identity::Actor},
	database::{
		native::Pool,
		provider_io::{open, run_owner, run_root},
	},
	error::CredentialReason,
	semantic::{
		self,
		services::{
			memory_learning::{AuthorizedDuty, DutyPin, LearningStage},
			memory_models::{Models, PreparedModels},
			native_memory::definition,
		},
	},
};
use aidash_application::{OutsideTx, ports::memory::Allowance, tenancy::TEST_FIXTURE};
use aidash_domain::{
	memory::{Bank, Bounds, Policy, ProviderConfig, RoleModel, enrollment::Payer},
	registry::bindings::memory_defaults,
};
use reinhardt::test::{fixtures::server::test_server_guard, stub::StubRouter};
use rstest::rstest;
use serde_json::json;
use std::{
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

const TENANT: &str = "acme";

#[derive(Clone, Copy)]
enum Preparation {
	Managed,
	Run,
	Index,
}

#[derive(Clone, Copy)]
enum Withdrawn {
	Grant,
	ModelInference,
	GeneratedAgent,
}

/// A completed Run of Agent "a" that works under alice's Execution Grant.
struct Origin {
	store: Store,
	actor: Actor,
	identity: SubjectIdentity,
	bank: Bank,
	run: Uuid,
}

/// Built-in Memory's policy with its own embedding role and a Registry model.
fn policy() -> Policy {
	let entry = memory_defaults::definition(memory_defaults::MEMORY_ID, memory_defaults::VERSION)
		.unwrap()
		.unwrap();
	let mut policy = serde_json::from_value::<ProviderConfig>(entry.config)
		.unwrap()
		.policy;
	policy.extraction = RoleModel::Entry(reference("m"));
	policy.derivation = policy.extraction.clone();
	policy.reflection = policy.extraction.clone();
	policy.embedding = Some(reference("e"));
	policy.thread_index_embedding = false;
	policy
}

/// Both pools of the result share `connections`, so one transaction more than
/// that waits for this task itself and fails.
async fn limited(store: &Store, connections: u32) -> Store {
	let driver = store
		.pool
		.options()
		.clone()
		.max_connections(connections)
		.acquire_timeout(Duration::from_secs(5))
		.connect_with(store.pool.connect_options().as_ref().clone())
		.await
		.unwrap();
	let pool = Pool::from(driver).with_memory_recovery(store.pool.memory_recovery());
	Store {
		pool: pool.clone(),
		control_pool: pool,
		..store.clone()
	}
}

async fn execute(store: &Store, sql: &str) {
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let changed = native::query(sql)
		.execute(&mut *tx)
		.await
		.unwrap()
		.rows_affected();
	assert_eq!(changed, 1);
	tx.commit().await.unwrap();
}

impl Origin {
	async fn new(store: Store, thread: Uuid) -> Self {
		let actor = administrator(&store).await;
		let Actor::Subject(identity) = actor.clone() else {
			panic!("the fixture authenticates a Subject");
		};
		let bank = Bank {
			home: aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), TENANT)
				.to_string(),
			tenant: TENANT.into(),
			thread,
			participant: None,
		};
		let admitted = crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(outside, &store, &actor, thread, async |lease| {
				bank_id(lease, &bank, true).await
			})
			.await
		}))
		.await;
		assert!(admitted.unwrap().is_some());
		let run = completed_run(&store, &bank).await;
		let origin = Self {
			store,
			actor,
			identity,
			bank,
			run,
		};
		let grant = Query::insert()
			.into_table(Alias::new("authorization_execution"))
			.columns(
				[
					"run_id",
					"task_id",
					"thread_id",
					"tenant",
					"credential_id",
					"root_subject",
					"subject_chain",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.columns(["id", "task_id", "thread_id", "tenant"].map(Alias::new))
					.expr(Expr::value(origin.identity.credential_id))
					.expr(Expr::value(&origin.identity.subject))
					.expr(crate::database::text_array(origin.subject_chain()))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(run)))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		execute(&origin.store, &grant).await;
		origin
	}

	fn subject_chain(&self) -> Vec<String> {
		vec![
			self.identity.subject.clone(),
			aidash_domain::entities::agent_subject(&self.bank.home, "a", "1.0.0"),
		]
	}

	/// Prepare under a lease of `store` and close it again.
	async fn prepare(&self, store: &Store, preparation: Preparation) -> PreparedModels {
		let provider = builtin_memory();
		let bank = self.bank.clone();
		let operation = Uuid::now_v7();
		let digest = operation.to_string();
		let prepared = crate::database::run_owner(crate::database::run_root(async |outside| {
			Lease::scoped(
				outside,
				store,
				&self.actor,
				self.bank.thread,
				async |lease| {
					let prepared = match preparation {
						Preparation::Managed => {
							let model = definition(lease, TENANT, &reference("m"), "model")
								.await
								.unwrap();
							let duty = Uuid::now_v7();
							let authorized = AuthorizedDuty {
								external_scopes: vec![],
								pin: DutyPin {
									duty,
									revision: 1,
									stage: LearningStage::Consolidation,
								},
								payer: Payer::DeploymentHosted,
								model,
								charge: Charge {
									tenant: TENANT.into(),
									node: TENANT.into(),
									root_subject: self.identity.subject.clone(),
									duty,
								},
							};
							Models::resolve_managed(
								store,
								lease,
								provider,
								bank,
								policy(),
								operation,
								digest,
								authorized,
							)
							.await
						}
						Preparation::Run => {
							Models::resolve(
								store,
								lease,
								provider,
								bank,
								policy(),
								operation,
								digest,
								Some(self.run),
							)
							.await
						}
						Preparation::Index => {
							Models::resolve_index_origin(
								store,
								lease,
								provider,
								bank,
								policy(),
								operation,
								digest,
								&[self.run],
							)
							.await
						}
					};
					assert_eq!(open(), 1, "only the caller's lease stays open");
					prepared
				},
			)
			.await
		}))
		.await
		.unwrap();
		assert_eq!(open(), 0);
		prepared
	}

	async fn deny_model_inference(&self) {
		let bundle = json!({
			"tenant": TENANT,
			"subjects": {"alice": {"kind": "user"}},
			"policies": [
				{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
				{"id":"no-inference","effect":"deny","subjects":{"any":true},"actions":["model.infer"],"resources":{"kinds":["model"]}}
			],
		});
		Authorization {
			pool: self.store.pool.clone(),
		}
		.replace(
			TENANT,
			1,
			serde_json::from_value(bundle).unwrap(),
			"fixture",
		)
		.await
		.unwrap();
	}

	async fn remove_grant(&self) {
		let sql = Query::delete()
			.from_table(Alias::new("authorization_execution"))
			.and_where(Expr::col("run_id").eq(Expr::value(self.run)))
			.to_string(PostgresQueryBuilder);
		execute(&self.store, &sql).await;
	}

	/// Record that the Run's Agent was generated and has been stopped since.
	async fn stop_generated_agent(&self) -> Uuid {
		let spec = json!({"enabled": true});
		for (table, id, extra) in [
			("generation_policies", "id", None),
			("generation_policy_history", "policy_id", Some("actor")),
		] {
			let mut columns = vec!["tenant", id, "revision", "spec"];
			let mut row = Query::select();
			row.expr(Expr::value(TENANT))
				.expr(Expr::value("generated"))
				.expr(Expr::value(1_i64))
				.expr(Expr::value(spec.clone()));
			if let Some(actor) = extra {
				columns.push(actor);
				row.expr(Expr::value("fixture"));
			}
			let sql = Query::insert()
				.into_table(Alias::new(table))
				.columns(columns.into_iter().map(Alias::new))
				.from_subquery(row)
				.to_string(PostgresQueryBuilder);
			execute(&self.store, &sql).await;
		}
		let request = Uuid::now_v7();
		let sql = Query::insert()
			.into_table(Alias::new("generation_requests"))
			.columns(
				[
					"task_id",
					"thread_id",
					"local_task_id",
					"local_thread_id",
					"tenant",
					"node",
					"home_node",
					"agent_id",
					"agent_version",
					"id",
					"policy_id",
					"policy_revision",
					"credential_id",
					"root_subject",
					"subject_chain",
					"definition",
					"status",
					"reason",
					"depth",
					"expires_at",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.columns(
						[
							"task_id",
							"thread_id",
							"task_id",
							"thread_id",
							"tenant",
							"node",
							"home_node",
							"agent_id",
							"agent_version",
						]
						.map(Alias::new),
					)
					.expr(Expr::value(request))
					.expr(Expr::value("generated"))
					.expr(Expr::value(1_i64))
					.expr(Expr::value(self.identity.credential_id))
					.expr(Expr::value(&self.identity.subject))
					.expr(crate::database::text_array(self.subject_chain()))
					.expr(Expr::value(json!({})))
					.expr(Expr::value("STOPPED"))
					.expr(Expr::value("fixture"))
					.expr(Expr::value(1_i32))
					.expr(Expr::value(chrono::Utc::now() + chrono::Duration::hours(1)))
					.from(Alias::new("task_executions"))
					.and_where(Expr::col("id").eq(Expr::value(self.run)))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		execute(&self.store, &sql).await;
		request
	}

	async fn attempts(&self) -> i64 {
		let mut tx = self.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let count = native::query_scalar(
			&Query::select()
				.expr(reinhardt::query::Func::count(Expr::col("id").into()))
				.from(Alias::new("embedding_attempts"))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		count
	}
}

/// A Run's registry reads are recorded in a transaction of their own (ADR
/// 0220), so its origin needs a second connection. Work outside a Run records
/// none and must finish on one.
#[rstest]
#[case::managed(Preparation::Managed, 1)]
#[case::run(Preparation::Run, 2)]
#[case::index(Preparation::Index, 2)]
#[tokio::test]
async fn origins_never_open_a_transaction_beside_the_callers_lease(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] preparation: Preparation,
	#[case] connections: u32,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let origin = Origin::new(store, thread).await;
	let store = limited(&origin.store, connections).await;
	run_owner(run_root(async |outside: &mut OutsideTx| {
		let prepared = origin.prepare(&store, preparation).await;
		let models = prepared.resolve_origins(outside).await.unwrap();
		assert_eq!(open(), 0);
		models.require_origins(outside, None).await.unwrap();
		assert_eq!(open(), 0);
	}))
	.await;
}

#[rstest]
#[tokio::test]
async fn every_origin_check_refuses_a_credential_revoked_after_the_callers_lease(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let origin = Origin::new(store, thread).await;
	run_owner(run_root(async |outside: &mut OutsideTx| {
		let models = origin
			.prepare(&origin.store, Preparation::Run)
			.await
			.resolve_origins(outside)
			.await
			.unwrap();
		let model = reference("m");
		let config: EmbeddingConfig = serde_json::from_value(
			models
				.role(&reference("e"), "embedding")
				.unwrap()
				.config
				.clone(),
		)
		.unwrap();
		let query = crate::generation::embedding::Origin::Query(Some(origin.run));
		models.require_origins(outside, Some(&model)).await.unwrap();
		models
			.model_attribution(outside, Uuid::now_v7())
			.await
			.unwrap();
		models
			.reserve_embedding(outside, &config, "leave", query, false)
			.await
			.unwrap();

		Authorization {
			pool: origin.store.pool.clone(),
		}
		.revoke_credential(TENANT, origin.identity.credential_id)
		.await
		.unwrap();

		assert!(matches!(
			models.require_origins(outside, Some(&model)).await,
			Err(Error::CredentialUnauthorized(CredentialReason::Revoked))
		));
		assert!(matches!(
			models.model_attribution(outside, Uuid::now_v7()).await,
			Err(Error::CredentialUnauthorized(CredentialReason::Revoked))
		));
		assert!(matches!(
			models
				.reserve_embedding(outside, &config, "leave", query, false)
				.await,
			Err(Error::CredentialUnauthorized(CredentialReason::Revoked))
		));
		assert_eq!(open(), 0);
	}))
	.await;
}

#[rstest]
#[case::grant(Withdrawn::Grant)]
#[case::model_inference(Withdrawn::ModelInference)]
#[case::generated_agent(Withdrawn::GeneratedAgent)]
#[tokio::test]
async fn an_origin_check_follows_what_was_withdrawn_after_the_callers_lease(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
	#[case] withdrawn: Withdrawn,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let origin = Origin::new(store, thread).await;
	run_owner(run_root(async |outside: &mut OutsideTx| {
		let models = origin
			.prepare(&origin.store, Preparation::Run)
			.await
			.resolve_origins(outside)
			.await
			.unwrap();
		let model = reference("m");
		models.require_origins(outside, Some(&model)).await.unwrap();
		match withdrawn {
			Withdrawn::Grant => origin.remove_grant().await,
			Withdrawn::ModelInference => origin.deny_model_inference().await,
			Withdrawn::GeneratedAgent => {
				origin.stop_generated_agent().await;
			}
		}
		assert!(matches!(
			models.require_origins(outside, Some(&model)).await,
			Err(Error::Forbidden)
		));
		assert_eq!(open(), 0);
	}))
	.await;
}

/// A switch replays a saved vector without asking the memory models, so only
/// the check before the attempt can refuse an origin stopped in the meantime.
#[rstest]
#[tokio::test]
async fn a_switch_refuses_a_stopped_origin_before_an_attempt_or_a_saved_vector(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	let database = database.await;
	let calls = Arc::new(AtomicUsize::new(0));
	let counted = calls.clone();
	let router = StubRouter::new()
		.post("/v1/embeddings", move |request: reinhardt::Request| {
			let input = request.json::<Value>().unwrap();
			let counted = counted.clone();
			async move {
				counted.fetch_add(1, Ordering::SeqCst);
				Ok(reinhardt::Response::ok()
					.with_json(&json!({
						"model": input["model"],
						"data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}],
						"usage": {"prompt_tokens": 1, "total_tokens": 1}
					}))
					.unwrap())
			}
		})
		.into_server_router();
	let server = test_server_guard(router).await;
	let (store, _, thread) = setup_endpoint(&database, bounds, &format!("{}/v1", server.url)).await;
	let origin = Origin::new(store, thread).await;
	crate::database::run_owner(crate::database::run_root(async |outside| {
		service::put(
			outside,
			&origin.store,
			&origin.actor,
			thread,
			semantic::PutEntry {
				key: "handbook".into(),
				expected_revision: 0,
				source: Source::Memory {
					text: "Annual leave".into(),
				},
				agent: None,
				metadata: json!({}),
			},
		)
		.await
	}))
	.await
	.unwrap();
	semantic::worker::sweep(&origin.store).await.unwrap();
	let entry = crate::database::run_owner(crate::database::run_root(async |outside| {
		service::entries(outside, &origin.store, &origin.actor, thread).await
	}))
	.await
	.unwrap()
	.remove(0);
	assert_eq!(entry.state, "READY");
	assert_eq!(calls.swap(0, Ordering::SeqCst), 1);

	let scope = TenancyScope::tenant(TENANT).unwrap();
	let settings = embedding_settings_command::set(&origin.store.pool, TENANT, reference("e"))
		.await
		.unwrap();
	let (claim, authority) = origin
		.store
		.pool
		.atomic(&scope, async |tx| {
			let claim = crate::apps::identity::repositories::embedding_settings::claim(
				tx,
				TENANT,
				settings.revision,
			)
			.await?;
			let authority: Value = native::query_scalar(
				&Query::select()
					.column(Alias::new("authority"))
					.from(Alias::new("semantic_entries"))
					.and_where(Expr::col("id").eq(Expr::value(entry.id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(tx)
			.await?;
			Ok((claim.unwrap(), authority))
		})
		.await
		.unwrap();

	run_owner(run_root(async |outside: &mut OutsideTx| {
		let embed = async |outside: &mut OutsideTx| {
			let models = origin.prepare(&origin.store, Preparation::Index).await;
			embedding::PendingEmbedding::embed(
				Box::new(UnitEmbedding {
					store: origin.store.clone(),
					replacement: Some(Replacement::claimed(&claim, &entry, &authority, "unit")),
					entry: entry.id,
					models,
					role: reference("e"),
					text: "Annual leave".into(),
					allowance: Allowance { calls: 1 },
				}),
				outside,
			)
			.await
		};
		let forbidden = |result| matches!(result, Err(aidash_application::Error::Forbidden));

		let request = origin.stop_generated_agent().await;
		// The Run itself still resolves: only the check before the attempt refuses.
		origin
			.prepare(&origin.store, Preparation::Index)
			.await
			.resolve_origins(outside)
			.await
			.unwrap();
		assert!(forbidden(embed(outside).await));
		assert_eq!(origin.attempts().await, 0);
		assert_eq!(calls.load(Ordering::SeqCst), 0);

		let sql = Query::update()
			.table(Alias::new("generation_requests"))
			.value_expr(Alias::new("agent_id"), Expr::value("another"))
			.and_where(Expr::col("id").eq(Expr::value(request)))
			.to_string(PostgresQueryBuilder);
		execute(&origin.store, &sql).await;
		assert_eq!(embed(outside).await.unwrap(), vec![1.0, 0.0, 0.0]);
		assert_eq!(origin.attempts().await, 1);
		assert_eq!(calls.load(Ordering::SeqCst), 1);

		let sql = Query::update()
			.table(Alias::new("generation_requests"))
			.value_expr(Alias::new("agent_id"), Expr::value("a"))
			.and_where(Expr::col("id").eq(Expr::value(request)))
			.to_string(PostgresQueryBuilder);
		execute(&origin.store, &sql).await;
		assert!(forbidden(embed(outside).await));
		assert_eq!(origin.attempts().await, 1);
		assert_eq!(calls.load(Ordering::SeqCst), 1);
	}))
	.await;
}
