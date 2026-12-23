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
			aidash_domain::ForbiddenReason::PolicyDenied,
		))?
		.time_zone)
}

/// A Tenant's stored default zone, if anyone set one.
pub(crate) async fn tenant(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<Option<String>> {
	Ok(Tenant::objects()
		.filter(Tenant::field_name().eq(tenant.to_owned()))
		.all_with_executor(tx)
		.await
		.map_err(reinhardt::core::exception::Error::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("tenant".into()))?
		.default_time_zone)
}

/// What recording a person's zone changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ZoneWrite {
	/// The person had no zone until this write.
	First,
	/// The person's earlier zone was replaced.
	Replaced,
	/// The person already had a zone, and `if_unset` kept it.
	Kept,
}

/// Records a person's zone. With `if_unset`, an existing zone stays and
/// nothing changes. The update itself decides whether it is the first zone:
/// PostgreSQL checks `time_zone IS NULL` again once it holds the row, so of
/// concurrent writers exactly one is told `First`.
pub(crate) async fn set_person(
	tx: &mut dyn TransactionExecutor,
	identity: Uuid,
	zone: &TimeZoneName,
	if_unset: bool,
) -> Result<ZoneWrite> {
	if update_person(tx, identity, zone, true).await? {
		return Ok(ZoneWrite::First);
	}
	if if_unset {
		return Ok(ZoneWrite::Kept);
	}
	if update_person(tx, identity, zone, false).await? {
		Ok(ZoneWrite::Replaced)
	} else {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}

/// Writes a person's zone, only over an absent one with `unset_only`. Returns
/// whether a row was written.
async fn update_person(
	tx: &mut dyn TransactionExecutor,
	identity: Uuid,
	zone: &TimeZoneName,
	unset_only: bool,
) -> Result<bool> {
	let mut update = Query::update();
	update
		.table(Alias::new(DashboardIdentity::table_name()))
		.value_expr(Alias::new("time_zone"), Expr::value(zone.as_str()))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(identity)));
	if unset_only {
		update.and_where(Expr::col(Alias::new("time_zone")).is_null());
	}
	let (sql, values) = update.build(PostgresQueryBuilder);
	Ok(tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected
		== 1)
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
