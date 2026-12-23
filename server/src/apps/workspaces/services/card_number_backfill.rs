//! Materialize creation-order ranks once, then look up each Thread by its id.
use reinhardt::query::{
	Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder,
	types::{OrderExpr, WindowStatement},
};

pub(crate) fn forward() -> String {
	let a = Alias::new;
	let window = WindowStatement {
		partition_by: vec![Expr::col("tenant").into(), Expr::col("node").into()],
		order_by: vec![OrderExpr::new("created_at"), OrderExpr::new("id")],
		frame: None,
	};
	let ranks = Query::select()
		.column(a("id"))
		.expr_as(Expr::row_number().over(window), a("number"))
		.from(a("threads"))
		.to_string(PostgresQueryBuilder);
	let rank = Query::select()
		.column(a("number"))
		.from(a("thread_ranks"))
		.and_where(Expr::col((a("thread_ranks"), a("id"))).equals((a("threads"), a("id"))))
		.to_owned();
	let cards = Query::update()
		.table(a("threads"))
		.value_expr(a("card_number"), Expr::subquery(rank))
		.to_string(PostgresQueryBuilder);
	let max = Query::select()
		.expr(Expr::cust("COALESCE(MAX(card_number), 0)"))
		.from(a("threads"))
		.and_where(Expr::col((a("threads"), a("tenant"))).equals((a("nodes"), a("tenant"))))
		.and_where(Expr::col((a("threads"), a("node"))).equals((a("nodes"), a("name"))))
		.to_owned();
	let counters = Query::update()
		.table(a("nodes"))
		.value_expr(a("last_card_number"), Expr::subquery(max))
		.to_string(PostgresQueryBuilder);
	// Reinhardt has no temporary CREATE TABLE AS ... ON COMMIT DROP operation.
	format!(
		"SET LOCAL aidash.scope = 'deployment';\nCREATE TEMPORARY TABLE thread_ranks ON COMMIT DROP AS {ranks};\nALTER TABLE thread_ranks ADD PRIMARY KEY (id);\n{cards};\n{counters};\n"
	)
}

/// One-Agent Subnodes created before links existed also belong to their
/// Conductor's Card. The original top-level sequence is never renumbered.
pub(crate) fn nest_existing_subnodes() -> String {
	use reinhardt::query::{ExprTrait, JoinType, TableRef};
	let a = Alias::new;
	let parent = |field: &'static str| {
		Query::select()
			.column((a("parent"), a(field)))
			.from(a("subnodes"))
			.join(
				JoinType::InnerJoin,
				a("tasks"),
				Expr::col((a("tasks"), a("id"))).equals((a("subnodes"), a("creator_task_id"))),
			)
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(a("threads"), a("parent")),
				Expr::col((a("parent"), a("id"))).equals((a("tasks"), a("thread_id"))),
			)
			.and_where(Expr::col((a("subnodes"), a("thread_id"))).equals((a("threads"), a("id"))))
			.and_where(Expr::col((a("parent"), a("tenant"))).equals((a("threads"), a("tenant"))))
			.and_where(Expr::col((a("parent"), a("conducted"))).eq(true))
			.and_where(Expr::col((a("subnodes"), a("creator_agent_id"))).eq("aidash.conductor"))
			.to_owned()
	};
	let mut update = Query::update();
	update
		.table(a("threads"))
		.value_expr(a("card_thread_id"), Expr::subquery(parent("id")))
		.value_expr(a("card_number"), Expr::value(None::<i64>));
	for column in ["created_by", "node_readable", "archived_at", "deleted_at"] {
		update.value_expr(a(column), Expr::subquery(parent(column)));
	}
	update.and_where(Expr::exists(parent("id")));
	format!(
		"SET LOCAL aidash.scope = 'deployment';\n{};\n",
		update.to_string(PostgresQueryBuilder)
	)
}
