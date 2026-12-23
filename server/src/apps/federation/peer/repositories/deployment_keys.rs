//! One authoritative sender schedule per Deployment. Optimistic compare-and-set
//! serializes independent management commands without a network call inside a DB lock.
use crate::{Error, Result, database::native::Pool};
use aidash_application::{
	federation::key::{DeploymentKeyRollover, DeploymentKeyStore},
	tenancy::TenancyScope,
};
use aidash_domain::nodes::DeploymentId;
use async_trait::async_trait;
use reinhardt::{
	db::orm::execution::convert_values,
	query::{
		Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
	},
};

pub(crate) struct PostgresDeploymentKeys {
	pub pool: Pool,
	pub deployment: DeploymentId,
}
#[async_trait]
impl DeploymentKeyStore for PostgresDeploymentKeys {
	async fn load(&self) -> aidash_application::Result<Option<DeploymentKeyRollover>> {
		Ok(self.read().await?)
	}
	async fn compare_and_set(
		&self,
		expected: Option<&DeploymentKeyRollover>,
		next: &DeploymentKeyRollover,
	) -> aidash_application::Result<bool> {
		Ok(self.replace(expected, next).await?)
	}
}
impl PostgresDeploymentKeys {
	async fn read(&self) -> Result<Option<DeploymentKeyRollover>> {
		let pool = self.pool.clone();
		let deployment = self.deployment.clone();
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
					let (sql, values) = Query::select()
						.column(Alias::new("state"))
						.from(Alias::new("deployment_key_rollovers"))
						.and_where(Expr::col("deployment").eq(Expr::value(deployment.to_string())))
						.build(PostgresQueryBuilder);
					let row = tx.fetch_optional(&sql, convert_values(values)).await?;
					row.map(|row| -> Result<DeploymentKeyRollover> {
						let text: String = row
							.get("state")
							.map_err(reinhardt::core::exception::Error::from)?;
						let state: DeploymentKeyRollover =
							serde_json::from_str(&text).map_err(|_| {
								Error::Invalid("invalid stored Deployment Key schedule".into())
							})?;
						state.validate(&deployment)?;
						Ok(state)
					})
					.transpose()
				})
				.await
			})
		})
		.await
		.map_err(|error| Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value
	}
	async fn replace(
		&self,
		expected: Option<&DeploymentKeyRollover>,
		next: &DeploymentKeyRollover,
	) -> Result<bool> {
		next.validate(&self.deployment)?;
		let next = serde_json::to_string(next)?;
		let (sql, values) = match expected {
			Some(expected) => {
				expected.validate(&self.deployment)?;
				Query::update()
					.table(Alias::new("deployment_key_rollovers"))
					.value(Alias::new("state"), Expr::value(next))
					.and_where(Expr::col("deployment").eq(Expr::value(self.deployment.to_string())))
					.and_where(Expr::col("state").eq(Expr::value(serde_json::to_string(expected)?)))
					.build(PostgresQueryBuilder)
			}
			None => Query::insert()
				.into_table(Alias::new("deployment_key_rollovers"))
				.columns([Alias::new("deployment"), Alias::new("state")])
				.values_panic([Expr::value(self.deployment.to_string()), Expr::value(next)])
				.on_conflict(
					OnConflict::column(Alias::new("deployment"))
						.do_nothing()
						.to_owned(),
				)
				.build(PostgresQueryBuilder),
		};
		let pool = self.pool.clone();
		let params = convert_values(values);
		let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				pool.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
					let changed = tx.execute(&sql, params).await?;
					Ok(changed.rows_affected == 1)
				})
				.await
			})
		})
		.await
		.map_err(|error| Error::Conflict(error.to_string()))?;
		output.apply_refusal_note();
		output.value
	}
}

#[cfg(test)]
#[path = "../tests/deployment_keys.rs"]
mod tests;
