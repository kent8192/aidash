//! Exercise the control routes from a durable pause without running a provider.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::federation::Federation;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use serde_json::{Value, json};
use uuid::Uuid;

pub(super) async fn pause_for_summary_exhaustion(
	f: &Federation,
	run: Uuid,
	pause_id: Uuid,
	scope: &str,
	control_source: &str,
) {
	let mut paused = f.store.run(&TEST_FIXTURE, run).await.unwrap();
	paused.recovery.context_reason =
		Some(aidash_domain::context::recovery::Failure::SummaryAllowanceExhausted);
	paused.recovery.summary_exhaustion = Some(
		serde_json::from_value(json!({
			"pause_id":pause_id, "scope":scope, "used":8, "limit":8,
			"last_reduction_tokens":512, "needed_tokens":2048,
		}))
		.unwrap(),
	);
	let pending = aidash_domain::run_state::encode(&paused.state, &paused.recovery).unwrap();
	let query = Query::update()
		.table(Alias::new("task_executions"))
		.value(Alias::new("control"), "PAUSED")
		.value(Alias::new("control_source"), control_source)
		.value_expr(Alias::new("lease_owner"), Expr::value(Option::<Uuid>::None))
		.value(
			Alias::new("causes"),
			serde_json::to_value(aidash_domain::run_state::CurrentWait::paused(
				"summary allowance exhausted",
			))
			.map(|wait| json!({"current_wait": wait}))
			.unwrap(),
		)
		.value_expr(Alias::new("pending"), Expr::value(pending))
		.and_where(Expr::col("id").eq(Expr::value(run)))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		sqlx::query(&query)
			.execute(f.store.pool.fixture_driver())
			.await
			.unwrap()
			.rows_affected(),
		1
	);
	let release = Query::delete()
		.from_table(Alias::new("run_leases"))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&release)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
}

pub(super) async fn manual_recompaction_events(f: &Federation, run: Uuid) -> Vec<Value> {
	f.store
		.events(&TEST_FIXTURE, 0, None, 10_000)
		.await
		.unwrap()
		.into_iter()
		.filter(|event| {
			event.kind == "execution.manual_recompaction" && event.data["run_id"] == json!(run)
		})
		.map(|event| event.data)
		.collect()
}
