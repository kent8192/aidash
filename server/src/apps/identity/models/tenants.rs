//! The root record of every Tenant (ADR 0050). It is Deployment-wide and is
//! never deleted: purge clears only the label, so a Tenant name is never reused.

use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "identity", table_name = "tenants")]
#[derive(Serialize, Deserialize)]
pub struct Tenant {
	#[field(primary_key = true, field_type = "text")]
	pub name: String,
	#[field(null = true)]
	pub conductor_model: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	#[field(null = true)]
	pub goal_judge_model: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	#[field(null = true)]
	pub judgment_settings: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	/// The Tenant label; absent only after purge or for Tenants that predate it.
	#[field(field_type = "text", null = true)]
	pub label: Option<String>,
	#[field(default = false)]
	pub personal: bool,
	/// An optional Tenant ceiling, in seconds, below the Deployment maximum.
	#[field(null = true)]
	pub credential_max_seconds: Option<i64>,
	/// The Tenant's default IANA time zone (#1867); absent means UTC.
	#[field(field_type = "text", null = true)]
	pub default_time_zone: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
	/// `identity`, `deployment_administrator`, or `host_access` for the creator.
	#[field(field_type = "text")]
	pub created_by_kind: String,
	/// The creating External Identity: the Tenant Creator, or the Deployment
	/// Administrator's own identity when one acted through a browser session.
	#[rel(
		foreign_key,
		db_column = "created_by_identity",
		db_constraint = "tenants_created_by_identity_fkey",
		db_index = false,
		null = true
	)]
	pub created_by_identity: ForeignKeyField<crate::apps::identity::models::DashboardIdentity>,
}

use crate::{Result, database::native};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};

impl Tenant {
	/// Serialize lifetime changes with issuance, including when no override
	/// exists. A change takes this before the rows of whoever asks (ADR 0256);
	/// an issuance that is late is refused instead of waiting.
	pub(crate) async fn credential_maximum(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		deployment: i64,
		exclusive: bool,
	) -> Result<i64> {
		let row = crate::database::lock_order::late::query_optional(
			tx,
			crate::database::lock_order::LockResource::Tenants,
			vec![crate::database::lock_order::LockKey::Text(
				tenant.to_owned(),
			)],
			if exclusive {
				crate::database::lock_order::LockMode::Update
			} else {
				crate::database::lock_order::LockMode::Share
			},
			Query::select()
				.column(Alias::new("credential_max_seconds"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("name").eq(tenant.to_owned()))
				.to_owned(),
		)
		.await?
		.ok_or(crate::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
		// A NULL maximum reads as `None` through `QueryRow`: the Deployment's applies.
		let configured: Option<i64> =
			reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner())
				.get("credential_max_seconds");
		Ok(configured.unwrap_or(deployment).min(deployment))
	}
	/// Registry seeding and usage sampling also run as a worker. The default
	/// ORM projection would include the server-only home_cell column.
	pub(crate) async fn names(
		tx: &mut dyn TransactionExecutor,
	) -> Result<Vec<aidash_domain::tenancy::TenantName>> {
		let sql = Query::select()
			.column(Alias::new("name"))
			.from(Alias::new(Self::table_name()))
			.order_by("created_at", Order::Asc)
			.order_by("name", Order::Asc)
			.to_string(PostgresQueryBuilder);
		native::query_scalar::<String>(&sql)
			.scalar_all(tx)
			.await?
			.into_iter()
			.map(|name| Ok(aidash_domain::tenancy::TenantName::new(name)?))
			.collect()
	}

	/// Startup checks issuer restrictions under the same column grants.
	pub(crate) async fn personal_flags(
		tx: &mut dyn TransactionExecutor,
		names: &std::collections::BTreeSet<String>,
	) -> Result<std::collections::BTreeMap<String, bool>> {
		let sql = Query::select()
			.columns(["name", "personal"].map(Alias::new))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("name").is_in(names.iter().cloned()))
			.to_string(PostgresQueryBuilder);
		native::query(&sql)
			.fetch_all(tx)
			.await?
			.into_iter()
			.map(|row| Ok((row.try_get("name")?, row.try_get("personal")?)))
			.collect()
	}
	/// Whether `tenant` has a root record, held against deletion until the
	/// transaction ends.
	pub(crate) async fn exists(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<bool> {
		Ok(crate::database::lock_order::query_optional(
			tx,
			crate::database::lock_order::LockResource::Tenants,
			vec![crate::database::lock_order::LockKey::Text(
				tenant.to_owned(),
			)],
			crate::database::lock_order::LockMode::KeyShare,
			None,
			Query::select()
				.column(Alias::new("name"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("name").eq(Expr::value(tenant)))
				.to_owned(),
			None,
		)
		.await?
		.is_some())
	}
}
