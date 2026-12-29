//! The origin of an embedding, checked again after the caller's lease (#2144).
use super::*;
use crate::database::fixture::PoolFixture as _;
use crate::{
	apps::{
		execution::test_database::{DatabaseFixture, database},
		knowledge::repositories::{
			fixture::{administrator, completed_run, reference, setup},
			native_memory::bank_id,
		},
	},
	authorization::identity::Actor,
	database::provider_io::{open, run_owner, run_root},
	semantic::services::native_memory::definition,
};
use aidash_application::{OutsideTx, tenancy::TEST_FIXTURE};
use aidash_domain::memory::Bank;
use rstest::rstest;
use serde_json::json;

const TENANT: &str = "acme";

/// A completed Run of Agent "a" that works under alice's Execution Grant.
struct Origin {
	store: Store,
	identity: SubjectIdentity,
	bank: Bank,
	run: Uuid,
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
		let Actor::Subject(identity) = &actor else {
			panic!("the fixture authenticates a Subject");
		};
		let identity = identity.clone();
		let bank = Bank {
			home: aidash_domain::nodes::NodeAddress::derived(store.deployment.as_str(), TENANT)
				.to_string(),
			tenant: TENANT.into(),
			thread,
			participant: None,
		};
		// The Run acts as its Agent too, so the Tenant's policy must know it.
		let (revision, mut policy): (i64, Value) = sqlx::query_as(
			"SELECT revision, document FROM authorization_bundles WHERE tenant = $1",
		)
		.bind(TENANT)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap();
		let agent = aidash_domain::entities::agent_subject(&bank.home, "a", "1.0.0");
		policy["subjects"][agent] = json!({
			"kind": "agent",
			"node": aidash_domain::nodes::NodeName::derived(TENANT).as_str(),
		});
		crate::authorization::Authorization {
			pool: store.pool.clone(),
		}
		.replace(
			TENANT,
			revision,
			serde_json::from_value(policy).unwrap(),
			"fixture",
		)
		.await
		.unwrap();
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

	/// Record that the Run's Agent was generated under the policy `spec`.
	async fn generated_agent(&self, status: &str, spec: Value) -> Uuid {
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
					.expr(Expr::value(status))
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
		self.count(
			Query::select()
				.expr(reinhardt::query::Func::count(Expr::col("id").into()))
				.from(Alias::new("embedding_attempts"))
				.to_owned(),
		)
		.await
	}

	async fn count(&self, query: reinhardt::query::SelectStatement) -> i64 {
		let mut tx = self.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let count = native::query_scalar(&query.to_string(PostgresQueryBuilder))
			.scalar_one(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		count
	}
}

/// The approval was made under a lease that has closed, and the Agent stopped
/// since, so nothing may be charged or sent.
#[rstest]
#[tokio::test]
async fn a_prepared_embedding_is_refused_when_its_generated_agent_stops_before_the_reservation(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let (store, _, thread) = setup(&database).await;
	let origin = Origin::new(store, thread).await;
	let spec = json!({
		"enabled": true,
		"template": {
			"id": "generated", "version": "1.0.0", "kind": "agent",
			"name": {"en": "Generated"}, "description": {"en": "Fixture"}, "config": {}
		},
		"permissions": {},
		"limits": {},
		"approval_required": false,
		"embedding": {"provider": reference("e"), "calls_per_agent": 1, "call_budget": 1},
	});
	let request = origin.generated_agent("ACTIVE", spec).await;
	run_owner(run_root(async |outside: &mut OutsideTx| {
		let scope = TenancyScope::tenant(TENANT).unwrap();
		let run: aidash_domain::Run = crate::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(origin.run)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(origin.store.pool.in_scope_with(outside, &scope))
		.await
		.unwrap();
		let call = crate::authorization::execution::with_run_access(
			outside,
			&origin.store,
			&run.metadata(),
			true,
			async |access| {
				let mut lease = Lease::Inherited(access);
				let role = definition(&mut lease, TENANT, &reference("e"), "embedding").await?;
				service::prepare_embedding(
					&origin.store,
					&mut lease,
					thread,
					&serde_json::from_value(role.config)?,
					"Annual leave",
					crate::generation::embedding::Origin::Query(Some(origin.run)),
				)
				.await
			},
		)
		.await
		.unwrap()
		.unwrap();

		let sql = Query::update()
			.table(Alias::new("generation_requests"))
			.value_expr(Alias::new("status"), Expr::value("STOPPED"))
			.and_where(Expr::col("id").eq(Expr::value(request)))
			.to_string(PostgresQueryBuilder);
		execute(&origin.store, &sql).await;

		let result = embedding::PendingEmbedding::embed(Box::new(call), outside).await;
		assert!(matches!(
			result,
			Err(aidash_application::Error::ForbiddenBecause(_))
		));
		assert_eq!(origin.attempts().await, 0);
	}))
	.await;
}

/// The Agent stops after the approval and before the transaction that charges.
#[rstest]
#[tokio::test]
async fn a_reservation_decides_again_in_the_transaction_that_charges(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::generation::repositories::embedding::Approval;
	use aidash_application::ports::generation::embedding::GenerationEmbeddingRepository as _;

	// Arrange
	let database = database.await;
	let (store, _, thread) = setup(&database).await;
	let origin = Origin::new(store, thread).await;
	let spec = json!({
		"enabled": true,
		"template": {
			"id": "generated", "version": "1.0.0", "kind": "agent",
			"name": {"en": "Generated"}, "description": {"en": "Fixture"}, "config": {}
		},
		"permissions": {},
		"limits": {},
		"approval_required": false,
		"embedding": {"provider": reference("e"), "calls_per_agent": 1, "call_budget": 1},
	});
	let request = origin.generated_agent("ACTIVE", spec).await;
	run_owner(run_root(async |outside: &mut OutsideTx| {
		let scope = TenancyScope::tenant(TENANT).unwrap();
		let run: aidash_domain::Run = crate::database::query_as(
			&Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(origin.run)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(origin.store.pool.in_scope_with(outside, &scope))
		.await
		.unwrap();
		let (authority, config) = crate::authorization::execution::with_run_access(
			outside,
			&origin.store,
			&run.metadata(),
			true,
			async |access| {
				let role = definition(
					&mut Lease::Inherited(access),
					TENANT,
					&reference("e"),
					"embedding",
				)
				.await?;
				let config: EmbeddingConfig = serde_json::from_value(role.config)?;
				Ok((access.pinned(&origin.store.pool)?, config))
			},
		)
		.await
		.unwrap()
		.unwrap();
		let repository = crate::bootstrap::generation_embedding_repository(
			&origin.store,
			scope.clone(),
			Approval {
				authorities: vec![authority],
				config,
				optional: false,
			},
		);
		let attempt = aidash_domain::generation::embedding::Attempt {
			id: Uuid::now_v7(),
			thread,
			origin: crate::generation::embedding::Origin::Query(Some(origin.run)),
			provider: reference("e"),
			request_bytes: 5,
		};
		// The approval holds: only the missing budget of this fixture refuses.
		let current = repository.reserve_all(outside, &[request], &attempt).await;
		assert!(matches!(
			current,
			Err(aidash_application::Error::Invalid(_))
		));

		// Act
		let sql = Query::update()
			.table(Alias::new("generation_requests"))
			.value_expr(Alias::new("status"), Expr::value("STOPPED"))
			.and_where(Expr::col("id").eq(Expr::value(request)))
			.to_string(PostgresQueryBuilder);
		execute(&origin.store, &sql).await;
		let stopped = repository.reserve_all(outside, &[request], &attempt).await;

		// Assert
		assert!(matches!(
			stopped,
			Err(aidash_application::Error::ForbiddenBecause(_))
		));
		assert_eq!(open(), 0);
	}))
	.await;
}
