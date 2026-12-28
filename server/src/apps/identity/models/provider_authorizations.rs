//! Pending Provider Authorizations. Each row binds one OAuth `state` to the
//! browser that started it, its dashboard session, its Tenant and the
//! Provider Credential it will write. A callback consumes the row exactly once.
use super::dashboard_administration::database_time;
use crate::database::native::Pool;
use crate::{Error, Result};
use aidash_application::tenancy::TenancyScope;
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Model;
use reinhardt::model;
use reinhardt::query::{Alias, Expr, Query};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Hashes are hex SHA-256 digests; the plaintext `state` and browser binding
/// exist only in the provider redirect and the browser's cookie.
#[model(app_label = "identity", table_name = "provider_authorizations")]
#[derive(Serialize, Deserialize)]
pub struct ProviderAuthorization {
	#[field(primary_key = true, field_type = "text")]
	pub state_hash: String,
	#[field(field_type = "text")]
	pub browser_hash: String,
	#[field]
	pub session_id: Uuid,
	/// The dashboard context selector (`deployment_administrator` or `mapping:<tenant>:<id>`) under
	/// which the callback re-derives and re-authorizes the actor.
	#[field(field_type = "text")]
	pub context: String,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub provider: String,
	#[field]
	pub provider_credential_id: Uuid,
	/// Present only for a reconnect, which rotates at this revision.
	#[field(null = true)]
	pub expected_revision: Option<i64>,
	#[field(field_type = "text")]
	pub pkce_verifier: String,
	#[field(field_type = "text")]
	pub callback_uri: String,
	#[field(field_type = "text")]
	pub return_to: String,
	#[field]
	pub expires_at: DateTime<Utc>,
}

const MAX_PENDING: i64 = 10_000;
const MAX_PENDING_PER_BROWSER: i64 = 8;

impl ProviderAuthorization {
	/// Stores this pending authorization. It supersedes any earlier pending
	/// authorization of the same browser, dashboard session and provider, so a
	/// declined consent, which arrives without `state`, always maps to exactly
	/// one row; the superseded flow's `state` is refused before any exchange.
	pub(crate) async fn reserve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
	) -> Result<()> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			crate::database::lock_order::advisory_xact(
				tx,
				crate::database::lock_order::LockResource::AdvisoryProviderAuthorization,
				crate::database::lock_order::LockKey::Int(71_003_258),
				vec![Expr::value(71_003_258_i64).into()],
			)
			.await?;
			let now = database_time(tx).await?;
			Self::objects()
				.filter(Self::field_expires_at().lte(now))
				.delete_with_conn(tx)
				.await?;
			Self::objects()
				.filter(Self::field_browser_hash().eq(self.browser_hash.clone()))
				.filter(Self::field_provider().eq(self.provider.clone()))
				.filter(Self::field_session_id().eq(self.session_id))
				.delete_with_conn(tx)
				.await?;
			let total = Self::objects().all().count_with_db(tx).await?;
			let pending = Self::objects()
				.filter(Self::field_browser_hash().eq(self.browser_hash.clone()))
				.count_with_db(tx)
				.await?;
			if total >= MAX_PENDING as usize || pending >= MAX_PENDING_PER_BROWSER as usize {
				return Err(Error::Conflict(
					"too many pending Provider Authorizations".into(),
				));
			}
			Self::objects().create_with_conn(tx, self).await?;
			Ok(())
		})
		.await
	}

	/// Deletes and returns the pending row for `state_hash`. Consumption commits
	/// even when the caller then rejects the row, so a `state` never works twice.
	pub(crate) async fn consume(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		state_hash: String,
	) -> Result<Self> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let row = crate::database::lock_order::queries::query_optional_model::<Self>(
				tx,
				crate::database::lock_order::LockResource::ProviderAuthorizations,
				vec![crate::database::lock_order::LockKey::Text(
					state_hash.clone(),
				)],
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(Alias::new(Self::table_name()))
					.and_where(reinhardt::query::ExprTrait::eq(
						Expr::col("state_hash"),
						state_hash,
					))
					.to_owned(),
			)
			.await?
			.ok_or(Error::Unauthorized)?;
			Self::objects()
				.filter(Self::field_state_hash().eq(row.state_hash.clone()))
				.delete_with_conn(tx)
				.await?;
			let now = database_time(tx).await?;
			Ok((row, now))
		})
		.await
		.and_then(|(row, now): (Self, DateTime<Utc>)| {
			if row.expires_at <= now {
				return Err(Error::Unauthorized);
			}
			Ok(row)
		})
	}

	/// Deletes and returns the one unexpired pending row of a browser,
	/// provider and dashboard session; [`Self::reserve`] keeps at most one.
	/// Only a declined consent uses it, because OpenRouter omits `state` from
	/// that redirect; the row never reaches an exchange.
	pub(crate) async fn consume_declined(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		browser_hash: String,
		provider: &str,
		session_id: Uuid,
	) -> Result<Self> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let now = database_time(tx).await?;
			let mut rows = crate::database::lock_order::queries::query_all_models::<Self>(
				tx,
				crate::database::lock_order::LockResource::ProviderAuthorizations,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(Alias::new(Self::table_name()))
					.and_where(reinhardt::query::ExprTrait::eq(
						Expr::col("browser_hash"),
						browser_hash,
					))
					.and_where(reinhardt::query::ExprTrait::eq(
						Expr::col("provider"),
						provider.to_owned(),
					))
					.and_where(reinhardt::query::ExprTrait::eq(
						Expr::col("session_id"),
						Expr::value(session_id),
					))
					.and_where(reinhardt::query::ExprTrait::gt(
						Expr::col("expires_at"),
						Expr::value(now),
					))
					.order_by(Alias::new("state_hash"), reinhardt::query::Order::Asc)
					.to_owned(),
				None,
			)
			.await?;
			// Never guess between flows: an ambiguous denial consumes nothing.
			let row = match (rows.pop(), rows.is_empty()) {
				(Some(row), true) => row,
				_ => return Err(Error::Unauthorized),
			};
			Self::objects()
				.filter(Self::field_state_hash().eq(row.state_hash.clone()))
				.delete_with_conn(tx)
				.await?;
			Ok(row)
		})
		.await
	}
}
