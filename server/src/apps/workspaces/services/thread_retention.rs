//! Periodic archive and expiry. Discovery runs deployment-wide; deletion
//! rechecks the current Tenant setting inside the ordinary deletion transaction.
use crate::{
	Result,
	authorization::{Authorization, access::Access, identity::SubjectIdentity},
	database::native,
	store::Store,
};
use aidash_application::{
	ports::capabilities::thread_lifecycle::ThreadScope,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use chrono::{DateTime, Duration, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

pub async fn sweep(store: &Store) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
	let mut tx = store.pool.begin(&scope).await?;
	let threshold = Utc::now() - Duration::days(30);
	let sql = Query::update()
		.table(Alias::new("threads"))
		.value_expr(
			Alias::new("archived_at"),
			Expr::col("closed_at").add(Expr::cust("INTERVAL '30 days'")),
		)
		.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
		.and_where(Expr::col("conducted").eq(true))
		.and_where(Expr::col("closed_at").lte(Expr::value(threshold)))
		.and_where(Expr::col("archived_at").is_null())
		.and_where(Expr::col("deleted_at").is_null())
		.to_string(PostgresQueryBuilder);
	native::query(&sql).execute(&mut *tx).await?;
	let settings = Query::select()
		.column(Alias::new("archived_thread_retention_days"))
		.from(Alias::new("tenant_execution_settings"))
		.and_where(Expr::col("tenant").equals((Alias::new("threads"), Alias::new("tenant"))))
		.to_owned();
	let days = reinhardt::query::SimpleExpr::CustomWithExpr(
		"COALESCE(?, 365) * INTERVAL '1 day'".into(),
		vec![Expr::subquery(settings).into()],
	);
	let sql = Query::select()
		.columns(["tenant", "id"].map(Alias::new))
		.from(Alias::new("threads"))
		.and_where(
			Expr::col("archived_at")
				.add(days)
				.lte(Expr::value(Utc::now())),
		)
		.and_where(Expr::col("deleted_at").is_null())
		.to_string(PostgresQueryBuilder);
	let due: Vec<(String, Uuid)> = native::query_as(&sql)
		.columns(&["tenant", "id"])
		.fetch_all(&mut *tx)
		.await?;
	tx.commit().await?;
	for (tenant, id) in due {
		if let Err(error) = expire(store, &tenant, id).await {
			tracing::warn!(%error,%id,"archived Thread deletion failed");
		}
	}
	Ok(())
}
async fn expire(store: &Store, tenant: &str, id: Uuid) -> Result<()> {
	let mut tx = store.pool.begin(&TenancyScope::tenant(tenant)?).await?;
	let snapshot = Authorization::load(&mut tx, tenant).await?;
	let identity = SubjectIdentity {
		http_session: None,
		tenant: tenant.into(),
		subject: "thread-retention".into(),
		credential_id: Uuid::nil(),
	};
	let settings =
		crate::apps::identity::repositories::execution_settings::get(&mut *tx, tenant).await?;
	let mut access = Access::from_transaction(
		tx,
		&store.pool,
		store.deployment.as_str(),
		None,
		&identity,
		snapshot,
	);
	let result = async {
		let mut scope = crate::apps::execution::repositories::thread_lifecycle::Scope {
			store,
			access: &mut access,
		};
		scope.serialize().await?;
		scope.lock_for_deletion(id).await?;
		let sql = Query::select()
			.column(Alias::new("archived_at"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder);
		let archived: Option<DateTime<Utc>> = native::query_scalar(&sql)
			.scalar_one(&mut **scope.access.tx)
			.await?;
		if archived.is_some_and(|at| {
			at + Duration::days(settings.archived_thread_retention_days.into()) <= Utc::now()
		}) {
			aidash_application::capabilities::thread_lifecycle::erase(&mut scope, id).await?;
		}
		Ok(())
	}
	.await;
	access.finish(result).await
}
