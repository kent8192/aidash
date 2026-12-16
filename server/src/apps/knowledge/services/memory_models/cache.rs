//! Memory roles have independent instructions. A role never broadens the
//! evidence supplied by its caller to increase cache reuse.
use crate::{Result, database::native, store::Store};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::projection::{CacheScope, rollout::Pin};
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use uuid::Uuid;

pub(super) async fn pinned_scope(
	store: &Store,
	tenant: &str,
	run: Uuid,
) -> Result<Option<CacheScope>> {
	let scope = TenancyScope::tenant(tenant)?;
	let query = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"jsonb_extract_path".into_iden(),
			vec![Expr::col("context").into(), Expr::value("cache_pin").into()],
		))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("id").eq(Expr::value(run)))
		.to_string(PostgresQueryBuilder);
	let value = native::query_scalar::<Option<serde_json::Value>>(&query)
		.scalar_optional(store.pool.in_scope(&scope))
		.await?
		.flatten();
	let pin = value.map(serde_json::from_value::<Pin>).transpose()?;
	Ok(crate::apps::execution::repositories::cache::model_call_scope(store, pin, tenant)?)
}
