//! Read-only Reinhardt Query diagnostics for the remote-memory cluster fixtures.
use reinhardt::query::{Alias, Expr, IntoIden, PostgresQueryBuilder, Query, SimpleExpr};

fn rows(table: &str, columns: &[&str], predicate: &str) -> String {
	rows_where(table, columns, Expr::cust(predicate).into())
}

fn rows_where(table: &str, columns: &[&str], predicate: SimpleExpr) -> String {
	let mut row = Query::select();
	row.columns(columns.iter().map(|name| Alias::new(*name)))
		.from(Alias::new(table))
		.and_where(predicate);
	Query::select()
		.expr(SimpleExpr::FunctionCall(
			"row_to_json".into_iden(),
			vec![Expr::col(Alias::new("e")).into()],
		))
		.from_subquery(row.to_owned(), Alias::new("e"))
		.to_string(PostgresQueryBuilder)
}

pub(super) fn document() -> serde_json::Value {
	let attempts = Expr::col(Alias::new("operation_id")).in_subquery(
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("semantic_remote_operations"))
			.and_where(Expr::cust("admission_id=:'run'::uuid"))
			.to_owned(),
	);
	serde_json::json!({
		"pgroonga_ready": super::acceptance::pgroonga_ready(),
		"runs": rows("task_executions", &["id", "task_id", "thread_id", "agent_id", "agent_version", "phase", "control", "pending", "lease_owner"], "task_id=:'task'::uuid"),
		"run_leases": rows("run_leases", &["run_id", "owner", "until"], "run_id=:'run'::uuid"),
		"origins": rows("authorization_task_origins", &["task_id", "source_run_id", "subject_chain"], "task_id=:'task'::uuid"),
		"receipts": rows("semantic_remote_receipts", &["operation_id", "run_id", "digest", "receipt"], "run_id=:'run'::uuid"),
		"operations": rows("semantic_remote_operations", &["id", "state", "cycle", "failures", "attempt_id", "fence", "error"], "admission_id=:'run'::uuid"),
		"attempts": rows_where("semantic_remote_attempts", &["id", "operation_id", "fence", "state"], attempts.into()),
		"usage": rows("generation_remote_usage", &["request_id", "attempt_id", "operation_id", "purpose", "state", "reported_tokens"], "admission_id=:'run'::uuid"),
		"dispatches": rows("generation_remote_dispatches", &["attempt_id", "usage", "state", "peer_finalized"], "usage->>'admission_id'=:'run'"),
		"requests": rows("generation_requests", &["id", "home_node", "task_id", "agent_id", "agent_version", "status", "admission_id"], "task_id=:'task'::uuid"),
		"budgets": rows("generation_budgets", &["request_id", "used_tokens", "embedding_calls"], "TRUE")
	})
}

use reinhardt::query::QueryStatementBuilder;
