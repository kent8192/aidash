//! Persistent authorization_credentials records.

use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "identity", table_name = "authorization_credentials")]
#[derive(Serialize, Deserialize)]
pub struct AuthorizationCredential {
	#[field(primary_key = true)]
	pub id: uuid::Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub subject: String,
	#[field]
	pub token_hash: Vec<u8>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub expires_at: DateTime<Utc>,
	#[field(null = true)]
	pub revoked_at: Option<DateTime<Utc>>,
	#[field(field_type = "text")]
	pub issued_by: String,
	/// The Mapping a member issued this credential through for its own
	/// subject; the credential ends with it (ADR 0063).
	#[field(null = true)]
	pub mapping_id: Option<uuid::Uuid>,
	/// Set when an administrator shortens this credential's expiry.
	#[field(field_type = "text", null = true)]
	pub end_reason: Option<String>,
	#[field(null = true)]
	pub parent_id: Option<Uuid>,
}

use crate::apps::identity::serializers::identity::Credential;
use crate::database::native::Pool;
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, OrmExecutor};

impl AuthorizationCredential {
	pub(crate) fn contract(self) -> Credential {
		Credential {
			id: self.id,
			tenant: self.tenant,
			subject: self.subject,
			created_at: self.created_at,
			expires_at: self.expires_at,
			revoked_at: self.revoked_at,
			issued_by: self.issued_by,
			mapping_id: self.mapping_id,
			end_reason: self.end_reason,
			parent_id: self.parent_id,
		}
	}

	/// One page of the Tenant's exportable credentials, or only those issued
	/// through `issued_through`.
	pub(crate) async fn visible_page(
		db: &mut dyn TransactionExecutor,
		tenant: &str,
		issued_through: Option<Uuid>,
		offset: u64,
		active: bool,
	) -> Result<Vec<Credential>> {
		let mut credentials = Self::objects()
			.filter(Self::field_tenant().eq(tenant))
			.filter(Self::field_issued_by().ne("dashboard-oidc"));
		if let Some(mapping) = issued_through {
			credentials = credentials.filter(Self::field_mapping_id().eq(Some(mapping)));
		}
		if active {
			let now = super::dashboard_administration::database_time(db).await?;
			credentials = credentials
				.filter(Self::field_revoked_at().is_null())
				.filter(Self::field_expires_at().gt(now));
		}
		Ok(credentials
			.order_by(&["-created_at", "id"])
			.limit(200)
			.offset(offset as usize)
			.all_with_executor(db)
			.await
			.map_err(FrameworkError::from)?
			.into_iter()
			.map(Self::contract)
			.collect())
	}

	/// Returns the subset of `ids` whose credentials are neither revoked nor expired.
	pub(crate) async fn active_ids<E: OrmExecutor + TransactionExecutor>(
		db: &mut E,
		ids: Vec<Uuid>,
	) -> Result<std::collections::HashSet<Uuid>> {
		if ids.is_empty() {
			return Ok(Default::default());
		}
		let now = super::dashboard_administration::database_time(db).await?;
		Ok(Self::objects()
			.filter(Self::field_id().is_in(ids))
			.filter(Self::field_revoked_at().is_null())
			.filter(Self::field_expires_at().gt(now))
			.all_with_db(db)
			.await?
			.into_iter()
			.map(|row| row.id)
			.collect())
	}

	pub(crate) async fn revoke(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		tenant: &str,
		id: Uuid,
	) -> Result<Credential> {
		db.atomic_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
			let waiting = crate::database::authority_change::raise(tx, tenant).await?;
			let held = match super::AuthorizationBundle::lock_snapshot(tx, tenant, false).await {
				Ok(_) => Self::exportable(tx, tenant, id).await,
				Err(error) => Err(error),
			};
			waiting.settle(tx, held).await?;
			Self::revoke_in(tx, tenant, id).await
		})
		.await
	}

	/// Whether `id` is a credential of `tenant` issued through `mapping`. Reads
	/// without a lock, for deciding whether to wait for the credential at all.
	pub(crate) async fn issued_through(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		id: Uuid,
		mapping: Uuid,
	) -> Result<bool> {
		Ok(Self::objects()
			.filter(Self::field_id().eq(id))
			.filter(Self::field_tenant().eq(tenant))
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.is_some_and(|credential| credential.mapping_id == Some(mapping)))
	}

	/// An exportable credential of `tenant`, never a Mapping's own, locked for
	/// update. The revoker waits for readers that retain the credential here,
	/// before it appends its audit decision: holding the global audit cursor
	/// while waiting would deadlock with a reader that audits afterwards.
	pub(crate) async fn exportable(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		id: Uuid,
	) -> Result<Option<Self>> {
		use reinhardt::query::{Alias, ColumnRef, Expr, ExprTrait, Query};
		let keys = vec![crate::database::lock_order::LockKey::Uuid(id)];
		let behavior = crate::database::lock_order::late_in(
			&mut *tx,
			crate::database::lock_order::LockResource::AuthorizationCredentials,
			&keys,
		)
		.await?;
		crate::database::lock_order::queries::query_optional_model::<Self>(
			tx,
			crate::database::lock_order::LockResource::AuthorizationCredentials,
			keys,
			crate::database::lock_order::LockMode::Update,
			behavior,
			Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("issued_by").ne("dashboard-oidc"))
				.to_owned(),
		)
		.await
	}

	/// Idempotently revokes an exportable credential in the caller's transaction.
	pub(crate) async fn revoke_in(
		tx: &mut dyn TransactionExecutor,
		tenant: &str,
		id: Uuid,
	) -> Result<Credential> {
		use reinhardt::query::{Alias, ColumnRef, Expr, ExprTrait, Query};
		super::authority::authority_control(tx).await?;
		let mut row = crate::database::lock_order::queries::query_optional_model::<Self>(
			tx,
			crate::database::lock_order::LockResource::AuthorizationCredentials,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column(ColumnRef::Asterisk)
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(Expr::col("issued_by").ne("dashboard-oidc"))
				.to_owned(),
		)
		.await?
		.ok_or_else(|| Error::NotFound("credential".into()))?;
		if row.revoked_at.is_none() {
			row.revoked_at = Some(Utc::now());
			Self::objects()
				.save_with_executor(tx, &row)
				.await
				.map_err(FrameworkError::from)?;
		}
		Ok(row.contract())
	}
}

impl AuthorizationCredential {
	pub fn tenant_record_id(&self) -> String {
		self.tenant.clone()
	}
}
