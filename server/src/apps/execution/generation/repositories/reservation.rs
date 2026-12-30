//! Current policy/catalog locks and owned budget transactions implement usage ports.
use super::settlement::{NativeSettlementScope, counter};
use crate::store::Store;
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Result,
	ports::{
		catalog::CatalogScope,
		generation::{
			reservation::{
				GenerationReservationRepository, GenerationReservationScope,
				GenerationUsageAuthority,
			},
			settlement::GenerationSettlementScope,
		},
	},
};
use aidash_domain::{
	generation::{
		remote::{Attempt, ReservationBinding, Usage},
		requests::Request,
	},
	policy::Resource,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::ColumnRef::Asterisk;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use serde_json::Value;

use uuid::Uuid;

pub(crate) struct NativeUsageAuthority<'a> {
	pub catalog: crate::apps::identity::repositories::catalog::NativeCatalog<'a>,
}
#[async_trait]
impl GenerationUsageAuthority for NativeUsageAuthority<'_> {
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	async fn jobs(&mut self, node: &str) -> Result<Vec<Request>> {
		let access = &mut *self.catalog.0;

		Ok({
			let query_bind_1 = &access.identity.tenant;
			let query_bind_2 = node;
			let query_bind_3 = &access.subjects;
			crate::database::query_as(
			&Query::select()
				.column(Asterisk)
				.from(Alias::new("generation_requests"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(tenant=? AND (? || '/' || node || '/agents/' || agent_id || '@' || agent_version)=ANY(?))"
						.to_owned(),
					vec![
						Expr::value(query_bind_1.to_owned()).into(),
						Expr::value(query_bind_2.to_owned()).into(),
						crate::database::text_array(query_bind_3.to_owned()),
					],
				))
				.order_by(Alias::new("id"), Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?
		})
	}
	async fn policy_enabled(&mut self, job: &Request) -> Result<bool> {
		// This check runs at any point of a transaction, so it holds no row. A
		// policy's writers hold the Tenant's authorization policy for update,
		// which every `Access` shares until it ends.
		let policy =
			super::policy::read(&mut self.catalog.0.tx, &job.tenant, &job.policy_id).await?;
		Ok(policy.spec.enabled)
	}
	async fn task_model(&mut self, job: &Request) -> Result<Option<aidash_domain::TaskModel>> {
		Ok(self.catalog.0.task_read(job.task_id).await?.task_model)
	}
	async fn pinned_policy(&mut self, job: &Request) -> Result<Value> {
		let access = &mut *self.catalog.0;
		let value: Value = {
			let query_bind_1 = &job.tenant;
			let query_bind_2 = &job.policy_id;
			let query_bind_3 = job.policy_revision;
			crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("spec"))
					.from(Alias::new("generation_policy_history"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(tenant=? AND policy_id=? AND revision=?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
							Expr::value(query_bind_3.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_one(&mut **access.tx)
			.await?
		};
		Ok(value)
	}
	fn catalog(&mut self) -> &mut dyn CatalogScope {
		&mut self.catalog
	}
	fn remote_resource(&self, kind: &str, id: &str, attributes: Value) -> Resource {
		self.catalog.0.resource(kind, id, attributes)
	}
	async fn require(&mut self, resource: &Resource, action: &str) -> Result<()> {
		self.catalog
			.0
			.require(resource, action)
			.await
			.map_err(Into::into)
	}
}

pub(crate) struct NativeReservation {
	pub store: Store,
	/// The Tenant scope of the requests this repository settles.
	pub scope: TenancyScope,
}
struct Session<'a> {
	transaction: &'a mut crate::database::native::Transaction,
}
#[async_trait]
impl GenerationReservationRepository for NativeReservation {
	fn node_id(&self) -> &str {
		self.store.deployment.as_str()
	}
	async fn reserve_all(
		&self,
		jobs: &[Request],
		usage: &Usage,
		digest: &str,
	) -> Result<Vec<aidash_domain::generation::remote::Reserved>> {
		let store = self.store.clone();
		let scope = self.scope.clone();
		let node = self.store.deployment.to_string();
		let jobs = jobs.to_vec();
		let usage = usage.clone();
		let digest = digest.to_owned();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						let mut session = Session { transaction: tx };
						aidash_application::generation::reservation::reserve_in(
							&mut session,
							&node,
							&jobs,
							&usage,
							&digest,
						)
						.await
						.map_err(crate::Error::from)
					})
					.await
			})
		})
		.await
		.map_err(|_| aidash_application::Error::Conflict("node is draining".into()))?
		.value
		.map_err(Into::into)
	}
}
#[async_trait]
impl GenerationReservationScope for Session<'_> {
	async fn lock_attempt(&mut self, attempt: Uuid, digest: &str) -> Result<Attempt> {
		NativeSettlementScope {
			transaction: self.transaction,
		}
		.lock_attempt(attempt, digest)
		.await
	}
	async fn lock_budget(&mut self, job: &Request) -> Result<()> {
		let tx = &mut self.transaction;
		let mut budget_query = Query::select();
		budget_query
			.column(Alias::new("request_id"))
			.from(Alias::new("generation_budgets"))
			.and_where(Expr::col("request_id").eq(Expr::value(job.id)));
		// The attempt is locked first, so that a finished one is never charged,
		// and one attempt charges the budgets of several ancestors.
		let resource = crate::database::lock_order::LockResource::GenerationBudgets;
		let keys = vec![crate::database::lock_order::LockKey::Uuid(job.id)];
		let behavior = crate::database::lock_order::late(tx, resource, &keys);
		let _: Uuid = crate::database::lock_order::scalar_one(
			tx.as_mut(),
			resource,
			keys,
			crate::database::lock_order::LockMode::Update,
			behavior,
			budget_query,
		)
		.await?;
		Ok(())
	}
	async fn existing(
		&mut self,
		job: &Request,
		usage: &Usage,
	) -> Result<Option<ReservationBinding>> {
		let tx = &mut self.transaction;
		let existing: Option<(String, String)> = {
			let query_bind_1 = job.id;
			let query_bind_2 = usage.attempt_id;
			crate::database::native::query_as(
				&Query::select()
					.columns(["digest", "state"].map(Alias::new))
					.from(Alias::new("generation_remote_usage"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(request_id=? AND attempt_id=?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["digest", "state"])
			.fetch_optional(&mut **tx)
			.await?
		};
		existing
			.map(|(digest, state)| {
				Ok(ReservationBinding {
					digest,
					state: aidash_domain::generation::lifecycle::ReservationState::parse(&state)?,
				})
			})
			.transpose()
	}
	async fn debit_budget(&mut self, job: &Request, usage: &Usage) -> Result<u64> {
		let tx = &mut self.transaction;
		let mut q = Query::update();
		q.table(Alias::new("generation_budgets"))
			.and_where(Expr::cust("request_id=$1"));
		if let Some((counter, limit)) = counter(usage.purpose) {
			q.value_expr(Alias::new(counter), Expr::cust(format!("{counter}+1")))
				.and_where(Expr::cust(format!("{counter} < {limit}")));
		} else {
			return Ok(1);
		}
		let changed = crate::database::native::query(&q.to_string(PostgresQueryBuilder))
			.bind(job.id)
			.execute(&mut **tx)
			.await?;
		Ok(changed.rows_affected())
	}
	async fn insert(&mut self, job: &Request, usage: &Usage, digest: &str) -> Result<()> {
		let tx = &mut self.transaction;
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("generation_remote_usage"))
				.columns(
					[
						"request_id",
						"attempt_id",
						"operation_id",
						"dispatcher_node",
						"grant_id",
						"admission_id",
						"purpose",
						"digest",
						"tenant",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::cust("$1"))
						.expr(Expr::cust("$2"))
						.expr(Expr::cust("$3"))
						.expr(Expr::cust("$4"))
						.expr(Expr::cust("$5"))
						.expr(Expr::cust("$6"))
						.expr(Expr::cust("$7"))
						.expr(Expr::cust("$8"))
						.expr(crate::database::scope::tenant())
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder),
		)
		.bind(job.id)
		.bind(usage.attempt_id)
		.bind(usage.operation_id)
		.bind(&usage.dispatcher_node)
		.bind(usage.grant_id)
		.bind(usage.admission_id)
		.bind(usage.purpose.name())
		.bind(digest)
		.execute(&mut **tx)
		.await?;
		Ok(())
	}
}
