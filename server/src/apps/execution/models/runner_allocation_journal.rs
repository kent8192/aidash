//! Active Runner allocation journal identity per Deployment (ADR 0278).
//! Replacing stateless Runner Pods or failing over between Active-Standby
//! replicas updates the recorded active `runner_instance` instead of blocking
//! billing receipt delivery.
use crate::{Result, database::native::Pool};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::nodes::DeploymentId;
use chrono::{DateTime, Utc};
use reinhardt::{
	db::{
		backends::TransactionExecutor,
		orm::{Model, execution::convert_values},
	},
	model,
	query::{Alias, IntoValue, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "execution", table_name = "runner_allocation_journals")]
#[derive(Serialize, Deserialize)]
pub struct RunnerAllocationJournal {
	#[field(primary_key = true, field_type = "text")]
	pub deployment: String,
	#[field(field_type = "uuid")]
	pub runner_instance: Uuid,
	#[field]
	pub pinned_at: DateTime<Utc>,
}

/// Record the active Runner instance serving allocation receipts for `deployment`.
/// Active-Standby failover and Runner Pod replacement advance the recorded
/// instance without refusing receipt delivery (ADR 0278).
pub(crate) async fn confirm(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	deployment: &DeploymentId,
	instance: Uuid,
) -> Result<()> {
	pool.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
		// orm-query-exception: ON CONFLICT serializes concurrent failover updates across replicas.
		let (sql, values) = Query::insert()
			.into_table(Alias::new(RunnerAllocationJournal::table_name()))
			.columns(["deployment", "runner_instance", "pinned_at"].map(Alias::new))
			.values_panic([
				IntoValue::into_value(deployment.as_str()),
				IntoValue::into_value(instance),
				IntoValue::into_value(Utc::now()),
			])
			.on_conflict(
				OnConflict::column(Alias::new("deployment"))
					.update_columns([Alias::new("runner_instance"), Alias::new("pinned_at")])
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		TransactionExecutor::execute(tx, &sql, convert_values(values)).await?;
		Ok(())
	})
	.await
}
#[cfg(test)]
mod tests;
