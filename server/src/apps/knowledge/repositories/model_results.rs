//! Saved answers of the extraction model can quote their sources. They are kept
//! only as long as a retry may need them, and never after their Run was erased.
use crate::{Error, Result, database::native, store::Store};
use aidash_application::{
	OutsideTx,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::{
	memory::ProviderConfig,
	registry::bindings::memory_defaults::{MEMORY_ID, VERSION, definition},
};
use chrono::{Duration, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, SelectStatement,
	UpdateStatement,
};
use uuid::Uuid;

const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);
/// Answers removed in one maintenance pass.
const BATCH: u64 = 128;

/// Remove the answers of `attempts`. A purged attempt refuses both a replay and
/// the late settlement of a call that is still running.
fn purge(attempts: SelectStatement) -> UpdateStatement {
	Query::update()
		.table(Alias::new("memory_model_attempts"))
		.value_expr(Alias::new("output"), Expr::value(None::<serde_json::Value>))
		.value_expr(Alias::new("state"), Expr::value("purged"))
		.and_where(Expr::col("id").in_subquery(attempts))
		.and_where(Expr::col("state").ne("purged"))
		.to_owned()
}

fn attempts(operations: SelectStatement) -> SelectStatement {
	Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("memory_model_attempts"))
		.and_where(Expr::col("operation_id").in_subquery(operations))
		.and_where(Expr::col("state").ne("purged"))
		.to_owned()
}

/// Remove the answers that are older than the policy of Built-in Memory keeps them.
pub(crate) async fn sweep(outside: &mut OutsideTx, store: &Store) -> Result<u64> {
	let provider = definition(MEMORY_ID, VERSION)?
		.ok_or_else(|| Error::Internal("Built-in Memory is not defined".into()))?;
	let config: ProviderConfig = serde_json::from_value(provider.config)?;
	let kept = Duration::days(i64::from(config.policy.retention.model_result_days));
	// orm-query-exception: another statement embeds it as a subquery
	let expired = attempts(
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_model_operations"))
			.and_where(Expr::col("created_at").lt(Expr::value(Utc::now() - kept)))
			.to_owned(),
	)
	.limit(BATCH)
	.to_owned();
	// orm-query-exception: the attempts are selected through their operation's age
	let statement = purge(expired).to_string(PostgresQueryBuilder);
	store
		.pool
		.scoped_with(outside, &MAINTENANCE, async |tx| {
			Ok(native::query(&statement)
				.execute(&mut **tx)
				.await?
				.rows_affected())
		})
		.await
}

/// Remove every answer about the Thread of an erased Run. One answer can quote
/// several sources, so matching the text would not prove a complete erasure.
pub(crate) async fn erase_run(tx: &mut native::Transaction, run: Uuid) -> Result<()> {
	let thread = Query::select()
		.column(Alias::new("thread_id"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run)))
		.to_owned();
	let banks = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("memory_banks"))
		.and_where(Expr::col("thread_id").in_subquery(thread))
		.to_owned();
	let operations = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("memory_model_operations"))
		.and_where(Expr::col("bank_id").in_subquery(banks))
		.to_owned();
	// orm-query-exception: the attempts are selected through their operation, bank and Run
	let statement = purge(attempts(operations)).to_string(PostgresQueryBuilder);
	native::query(&statement).execute(&mut **tx).await?;
	Ok(())
}
