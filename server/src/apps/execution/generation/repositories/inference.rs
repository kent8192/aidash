//! Attribute provider-reported usage to the generated ancestors of a Run.
use crate::apps::execution::generation::models::GenerationUsage;
use crate::authorization::access::Access;
use aidash_application::tenancy::TenancyScope;
use aidash_application::{
	Result,
	ports::generation::inference::{GenerationInferenceAuthority, GenerationInferenceRepository},
};
use async_trait::async_trait;
use reinhardt::query::{
	Alias, Expr, Order, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use uuid::Uuid;

pub(crate) struct NativeInferenceAuthority<'a> {
	pub access: &'a mut Access,
}
#[async_trait]
impl GenerationInferenceAuthority for NativeInferenceAuthority<'_> {
	async fn requests(&mut self, node: &str) -> Result<Vec<Uuid>> {
		let access = &mut *self.access;
		let requests: Vec<Uuid> = {
			let query_bind_1 = &access.identity.tenant;
			let query_bind_2 = node;
			let query_bind_3 = &access.subjects;
			crate::database::native::query_scalar(&Query::select()
			.expr(SimpleExpr::from(Expr::col(Alias::new("id"))))
			.from(Alias::new("generation_requests"))
			.and_where(SimpleExpr::CustomWithExpr("(tenant = ? AND (? || '/' || node || '/agents/' || agent_id || '@' || agent_version) = ANY(?))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into(), crate::database::text_array(query_bind_3.to_owned())]))
			.order_by_expr(SimpleExpr::from(Expr::col(Alias::new("id"))), Order::Asc)
			.to_string(PostgresQueryBuilder))
	.scalar_all(&mut **access.tx)
	.await?
		};
		Ok(requests)
	}
}
pub(crate) struct NativeInferenceRepository {
	pub pool: crate::database::native::Pool,
	/// The Tenant scope of the generated requests receiving usage.
	pub scope: TenancyScope,
	pub node_id: String,
}
#[async_trait]
impl GenerationInferenceRepository for NativeInferenceRepository {
	fn node_id(&self) -> &str {
		&self.node_id
	}
	async fn record(
		&self,
		outside: &mut aidash_application::OutsideTx,
		requests: &[Uuid],
		run: Uuid,
		attempt: Uuid,
		reported: Option<i64>,
	) -> Result<()> {
		self.pool
			.scoped_with(outside, &self.scope, async |tx| {
				for request in requests {
					GenerationUsage::record(tx.as_mut(), *request, attempt, run, reported).await?;
				}
				Ok(())
			})
			.await
			.map_err(Into::into)
	}
}
