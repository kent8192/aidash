use reinhardt::query::{
	Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};

pub fn pid_query() -> String {
	Query::select()
		.expr(Expr::cust("pg_backend_pid()"))
		.to_string(PostgresQueryBuilder)
}

pub async fn wait(pool: &sqlx::PgPool, holder: i32) {
	let query = Query::select()
		.expr(Expr::exists(
			Query::select()
				.expr(Expr::value(1))
				.from("pg_stat_activity")
				.and_where(Expr::col("wait_event_type").eq("Lock"))
				.and_where(Expr::col("query").like(concat!("%aidash_lock_", "catalog_approval(%")))
				.and_where(SimpleExpr::CustomWithExpr(
					"? = ANY(pg_blocking_pids(pid))".into(),
					vec![Expr::value(holder).into()],
				))
				.to_owned(),
		))
		.to_string(PostgresQueryBuilder);
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		while !sqlx::query_scalar::<_, bool>(&query)
			.fetch_one(pool)
			.await
			.unwrap()
		{
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.unwrap_or_else(|_| panic!("no catalog approval reader waiting for backend {holder}"));
}
