//! Stored time zones of people and Tenants (#1867).
use crate::apps::identity::models::{DashboardIdentity, Tenant};
use crate::{Error, Result};
use aidash_domain::identity::time_zones::TimeZoneName;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

/// A person's own zone, if one is recorded.
pub(crate) async fn person(
	tx: &mut dyn TransactionExecutor,
	identity: Uuid,
) -> Result<Option<String>> {
	Ok(DashboardIdentity::objects()
		.filter(DashboardIdentity::field_id().eq(identity))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ReadRecheckFailed,
		))?
		.time_zone)
}

/// A Tenant's stored default zone, if anyone set one.
pub(crate) async fn tenant(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Option<String>> {
	// orm-query-exception: full Tenant reads include server-only home_cell.
	let sql = Query::select()
		.column(Alias::new("default_time_zone"))
		.from(Alias::new(Tenant::table_name()))
		.and_where(Expr::col("name").eq(tenant))
		.to_string(PostgresQueryBuilder);
	crate::database::native::query_scalar::<Option<String>>(&sql)
		.scalar_optional(tx)
		.await?
		.ok_or_else(|| Error::NotFound("tenant".into()))
}

/// Records a person's zone. With `if_unset`, an existing zone stays and
/// nothing changes. Returns whether this write recorded their first zone: the
/// row lock of the update decides it, so of two sessions only one can (#1867).
pub(crate) async fn set_person(
	tx: &mut dyn TransactionExecutor,
	identity: Uuid,
	zone: &TimeZoneName,
	if_unset: bool,
) -> Result<bool> {
	let mut update = Query::update();
	update
		.table(Alias::new(DashboardIdentity::table_name()))
		.value_expr(Alias::new("time_zone"), Expr::value(zone.as_str()))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(identity)));
	let mut first = update.clone();
	first.and_where(Expr::col(Alias::new("time_zone")).is_null());
	let (sql, values) = first.build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		== 1
	{
		return Ok(true);
	}
	if !if_unset {
		let (sql, values) = update.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
	}
	Ok(false)
}

/// Gives a Tenant the zone of its creator when nobody has set its default:
/// a Personal Tenant is made at first sign-in, before the browser has said
/// which zone its owner is in.
pub(crate) async fn adopt_creator_zone(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	creator: Uuid,
	zone: &TimeZoneName,
) -> Result<()> {
	let (sql, values) = Query::update()
		.table(Alias::new(Tenant::table_name()))
		.value_expr(Alias::new("default_time_zone"), Expr::value(zone.as_str()))
		.and_where(Expr::col(Alias::new("name")).eq(Expr::value(tenant)))
		.and_where(Expr::col(Alias::new("created_by_identity")).eq(Expr::value(creator)))
		.and_where(Expr::col(Alias::new("default_time_zone")).is_null())
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// Sets a Tenant's default zone.
pub(crate) async fn set_tenant(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	zone: &TimeZoneName,
) -> Result<()> {
	let (sql, values) = Query::update()
		.table(Alias::new(Tenant::table_name()))
		.value_expr(Alias::new("default_time_zone"), Expr::value(zone.as_str()))
		.and_where(Expr::col(Alias::new("name")).eq(Expr::value(tenant)))
		.build(PostgresQueryBuilder);
	if tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		!= 1
	{
		return Err(Error::NotFound("tenant".into()));
	}
	Ok(())
}
