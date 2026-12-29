//! Foreign lifecycle queries retain database-time retry CAS and original visibility boundaries.
use crate::{database::visibility::VisibilityEpoch, federation::Federation};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_application::{
	Result,
	ports::generation::{
		foreign::maintenance::{ForeignGenerationMaintenance, ForeignGenerationVisibility},
		provisioning::{GenerationProvisioning, GenerationTerminalScope},
	},
};
use aidash_domain::{RunPhase, generation::requests::Request};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, ColumnRef::Asterisk, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use serde_json::{Value, json};
use uuid::Uuid;
pub(crate) struct NativeMaintenance {
	pub federation: Federation,
	pub provisioning: super::super::provisioning::NativeProvisioning,
}
impl ForeignGenerationVisibility for VisibilityEpoch {}
/// Foreign generation maintenance reconciles intents and requests of every
/// Tenant.
fn reconcile() -> TenancyScope {
	TenancyScope::Deployment(DeploymentScopeReason::GenerationReconcile)
}

#[async_trait]
impl ForeignGenerationMaintenance for NativeMaintenance {
	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}
	async fn begin_visibility(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Box<dyn ForeignGenerationVisibility>> {
		Ok(Box::new(
			VisibilityEpoch::begin_for(outside, &self.federation.store, "maintenance").await?,
		))
	}
	async fn reserve_retry(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<u64> {
		let f = &self.federation;
		let reserved = { let query_bind_1 = id; crate::database::native::query(&Query::update()
			.table(Alias::new("generation_remote_intents")).value_expr(Alias::new("cancel_retry_at"), Expr::cust("CLOCK_TIMESTAMP() + INTERVAL '30 seconds'"))
			.and_where(SimpleExpr::CustomWithExpr("(id=? AND cancelled AND NOT cancel_delivered AND (cancel_retry_at IS NULL OR cancel_retry_at<=CLOCK_TIMESTAMP()))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into()]))
			.to_string(PostgresQueryBuilder))
	.execute(f.store.pool.in_scope_with(outside, &reconcile()))
	.await? }
	.rows_affected();
		Ok(reserved)
	}
	async fn send_cancel(
		&self,
		outside: &mut aidash_application::OutsideTx,
		target: &str,
		id: Uuid,
	) -> Result<bool> {
		let tenant: String = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("generation_remote_intents"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id=?)".to_owned(),
					vec![Expr::value(id.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(
			self.federation
				.store
				.pool
				.in_scope_with(outside, &reconcile()),
		)
		.await?;
		let home: String = crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::cust("binding->>'home_node'"))
				.from(Alias::new("generation_remote_intents"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(id=?)".to_owned(),
					vec![Expr::value(id.to_owned()).into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(
			self.federation
				.store
				.pool
				.in_scope_with(outside, &reconcile()),
		)
		.await?;
		let home = aidash_domain::nodes::NodeAddress::parse(&home)?;
		crate::authorization::peer::authority_request(
			&self.federation,
			&aidash_domain::federation::route::Sender {
				node: Some(home.node),
				..crate::authorization::peer::node_sender(&tenant)?
			},
			target,
			"/scoped/generation/cancel",
			&json!({"intent_id":id}),
		)
		.await
		.map_err(Into::into)
	}
	async fn mark_delivered(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<()> {
		let f = &self.federation;

		{
			let query_bind_1 = id;
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("generation_remote_intents"))
					.value(Alias::new("cancel_delivered"), true)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=? AND cancelled)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(PostgresQueryBuilder),
			)
			.execute(f.store.pool.in_scope_with(outside, &reconcile()))
			.await?
		};
		Ok(())
	}
	async fn pending(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<(Uuid, Value)>> {
		let f = &self.federation;
		let pending: Vec<(Uuid, Value)> = crate::database::native::query_as(
		&Query::select()
			.columns([Alias::new("id"), Alias::new("binding")])
			.from(Alias::new("generation_remote_intents"))
			.and_where(Expr::cust("cancelled AND NOT cancel_delivered AND (cancel_retry_at IS NULL OR cancel_retry_at<=CLOCK_TIMESTAMP())"))
			.order_by(Alias::new("cancel_retry_at"), reinhardt::query::Order::Asc)
			.limit(16)
			.to_string(PostgresQueryBuilder),
	).columns(&["id", "binding"])
	.fetch_all(f.store.pool.in_scope_with(outside, &reconcile()))
	.await?;
		Ok(pending)
	}
	async fn jobs(&self, outside: &mut aidash_application::OutsideTx) -> Result<Vec<Request>> {
		let f = &self.federation;
		let jobs:Vec<Request>=crate::database::query_as(&Query::select().column(reinhardt::query::ColumnRef::table_asterisk("g")).from_as(Alias::new("generation_requests"),Alias::new("g")).join(reinhardt::query::JoinType::LeftJoin, reinhardt::query::TableRef::table_alias(Alias::new("task_executions"), Alias::new("r")), Expr::cust("r.id=g.admission_id AND r.home_node=g.home_node"))
    .and_where(Expr::cust("g.local_task_id IS NULL AND g.status IN ('PENDING_APPROVAL','QUEUED','ACTIVE') AND (g.expires_at<=CLOCK_TIMESTAMP() OR r.phase IN ('COMPLETED','FAILED','CANCELLED'))"))
    .order_by((Alias::new("g"),Alias::new("created_at")),reinhardt::query::Order::Asc).limit(16).to_string(PostgresQueryBuilder)).fetch_all(f.store.pool.in_scope_with(outside, &reconcile())).await?;
		Ok(jobs)
	}
	async fn cancel_job(
		&self,
		outside: &mut aidash_application::OutsideTx,
		source: &str,
		id: Uuid,
	) -> Result<Option<Request>> {
		let f = &self.federation;
		let job: Option<Request> = {
			let query_bind_1 = source;
			let query_bind_2 = id.to_string();
			crate::database::query_as(
				&Query::select()
					.column(Asterisk)
					.from(Alias::new("generation_requests"))
					.and_where(SimpleExpr::CustomWithExpr(
						"(home_node=? AND foreign_intent->>'id'=?)".to_owned(),
						vec![
							Expr::value(query_bind_1.to_owned()).into(),
							Expr::value(query_bind_2.to_owned()).into(),
						],
					))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(f.store.pool.in_scope_with(outside, &reconcile()))
			.await?
		};
		Ok(job)
	}
	async fn run_phase(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<RunPhase> {
		Ok(self
			.federation
			.store
			.run(outside, &reconcile(), id)
			.await?
			.phase())
	}
	fn with_terminal<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		job: &'o Request,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn GenerationTerminalScope,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		self.provisioning.with_terminal(outside, job, work)
	}
	fn warn_cancel(&self, id: Uuid, error: &aidash_application::Error, retry: bool) {
		if retry {
			tracing::warn!(%error,%id,"remote generation cancellation retry failed");
		} else {
			tracing::warn!(%error,%id,"remote generation cancellation queued for retry");
		}
	}
	fn notify(&self) {
		self.federation.notify.notify_waiters();
	}
}
