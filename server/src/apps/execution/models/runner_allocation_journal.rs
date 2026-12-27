//! Deployment configuration, retained independently of every Tenant and Node.
//! One pin per Deployment survives native restarts; journal replacement is never auto-accepted.
use crate::{Error, Result, database::native::Pool};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::nodes::DeploymentId;
use chrono::{DateTime, Utc};
use reinhardt::{
	core::exception::Error as FrameworkError,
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

/// A missing pin permits a first registration. A different pin is never replaced.
async fn confirmed(
	tx: &mut dyn TransactionExecutor,
	deployment: &DeploymentId,
	instance: Uuid,
) -> Result<bool> {
	let Some(pin) = RunnerAllocationJournal::objects()
		.filter(RunnerAllocationJournal::field_deployment().eq(deployment.as_str().to_owned()))
		.values(&["runner_instance"])
		.rows_with_executor(tx)
		.await
		.map_err(FrameworkError::from)?
		.pop()
	else {
		return Ok(false);
	};
	if pin.get("runner_instance") != Some(instance) {
		return Err(Error::Internal(
			"allocation journal identity changed; restore the pinned journal".into(),
		));
	}
	Ok(true)
}

pub(crate) async fn confirm(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	deployment: &DeploymentId,
	instance: Uuid,
) -> Result<()> {
	pool.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
		if confirmed(tx, deployment, instance).await? {
			return Ok(());
		}

		// orm-query-exception: ON CONFLICT serializes competing first pins across replicas.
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
					.do_nothing()
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		let inserted = TransactionExecutor::execute(tx, &sql, convert_values(values)).await?;
		// A competing replica may have pinned its journal after the initial snapshot.
		if inserted.rows_affected == 1 || confirmed(tx, deployment, instance).await? {
			Ok(())
		} else {
			Err(Error::Internal("allocation journal pin unavailable".into()))
		}
	})
	.await
}
#[cfg(test)]
mod tests;
