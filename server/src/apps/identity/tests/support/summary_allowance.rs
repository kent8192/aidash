//! Exercise the control routes from a durable pause without running a provider.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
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
	let mut paused = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run).await
	})
	.await
	.unwrap();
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
	let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	assert_eq!(
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(Alias::new("control"), "PAUSED")
					.value(Alias::new("control_source"), control_source)
					.value_expr(
						Alias::new("control_revision"),
						Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
					)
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
					.and_where(Expr::col("id").eq(Expr::value(run)));
			},
		)
		.await
		.unwrap(),
		1
	);
	tx.commit().await.unwrap();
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
	aidash_server::database::test_root(async |outside| {
		f.store
			.events(outside, &TEST_FIXTURE, 0, None, 10_000)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.filter(|event| {
		event.kind == "execution.manual_recompaction" && event.data["run_id"] == json!(run)
	})
	.map(|event| event.data)
	.collect()
}
