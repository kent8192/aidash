//! Tenant model selection for the Conductor.
use crate::{Error, Result, database::native};
use aidash_domain::TaskModel;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;

pub(crate) async fn read(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Option<TaskModel>> {
	let value: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("conductor_model"))
			.from(Alias::new("tenants"))
			.and_where(Expr::col("name").eq(tenant))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await?;
	value
		.map(serde_json::from_value)
		.transpose()
		.map_err(Into::into)
}

pub(crate) async fn set(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	model: Option<&TaskModel>,
) -> Result<()> {
	if let Some(model) = model {
		model.validate()?;
		if !model.model.is_latest()
			&& super::goal_judge::registered(&mut *tx, &model.model)
				.await?
				.is_none()
		{
			return Err(Error::Invalid(
				"Conductor must name a registered model".into(),
			));
		}
	}
	let value = model.map(serde_json::to_value).transpose()?;
	native::query(
		&Query::update()
			.table(Alias::new("tenants"))
			.value_expr(Alias::new("conductor_model"), Expr::value(value))
			.and_where(Expr::col("name").eq(tenant))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}
