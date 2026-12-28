//! Browser authentication state and provider-status persistence.

use super::dashboard_administration::database_time;
use super::{
	DashboardIdentity, DashboardLoginTransaction, DashboardLogoutToken,
	DashboardRegistrationRequest, DashboardSession,
};
use crate::database::native::Pool;
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use chrono::{DateTime, Duration, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::orm::query::FieldAssignment;
use reinhardt::db::orm::{AtomicTransaction, Model, OrmExecutor, QueryRow};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, JoinType, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr, TableRef,
};
use std::{result::Result as StdResult, time::Instant};
use uuid::Uuid;

fn state_lock_key(state: &[u8]) -> String {
	use std::fmt::Write as _;
	let mut key = String::with_capacity(state.len() * 2);
	for byte in state {
		let _ = write!(&mut key, "{byte:02x}");
	}
	key
}

impl DashboardLoginTransaction {
	pub(crate) async fn consume_bound(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		state: Vec<u8>,
		browser: Vec<u8>,
	) -> Result<Self> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let row = crate::database::lock_order::queries::query_optional_model::<Self>(
				tx,
				crate::database::lock_order::LockResource::DashboardLoginTransactions,
				vec![crate::database::lock_order::LockKey::Text(state_lock_key(
					&state,
				))],
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(Alias::new(Self::table_name()))
					.and_where(Expr::col("state_hash").eq(Expr::value(state)))
					.to_owned(),
			)
			.await?
			.ok_or(Error::Unauthorized)?;
			if row.browser_hash != browser
				|| row.expires_at <= database_time(tx).await?
				|| row.issuer.is_none()
			{
				return Err(Error::Unauthorized);
			}
			Self::objects()
				.filter(Self::field_state_hash().eq(row.state_hash.clone()))
				.delete_with_conn(tx)
				.await?;
			Ok(row)
		})
		.await
	}

	pub(crate) async fn reserve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
	) -> Result<()> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			// Keep capacity admission short; discovery happens after commit.
			crate::database::lock_order::advisory_xact(
				tx,
				crate::database::lock_order::LockResource::AdvisoryDashboardAuthentication,
				crate::database::lock_order::LockKey::Int(71_003_204),
				vec![Expr::value(71_003_204_i64).into()],
			)
			.await?;
			let now = database_time(tx).await?;
			Self::objects()
				.filter(Self::field_expires_at().lte(now))
				.delete_with_conn(tx)
				.await?;
			let total = Self::objects().all().count_with_db(tx).await?;
			let pending = Self::objects()
				.filter(Self::field_browser_hash().eq(self.browser_hash.clone()))
				.count_with_db(tx)
				.await?;
			if total >= 10_000 || pending >= 8 {
				return Err(Error::Conflict("too many pending sign-ins".into()));
			}
			Self::objects().create_with_conn(tx, self).await?;
			Ok(())
		})
		.await
	}

	pub(crate) async fn release<E: OrmExecutor>(db: &mut E, state: Vec<u8>) -> Result<()> {
		Self::objects()
			.filter(Self::field_state_hash().eq(super::byte_key::ByteKey(state)))
			.delete_with_conn(db)
			.await?;
		Ok(())
	}

	pub(crate) async fn consume(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		state: Vec<u8>,
	) -> Result<Self> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let row = crate::database::lock_order::queries::query_optional_model::<Self>(
				tx,
				crate::database::lock_order::LockResource::DashboardLoginTransactions,
				vec![crate::database::lock_order::LockKey::Text(state_lock_key(
					&state,
				))],
				crate::database::lock_order::LockMode::Update,
				None,
				Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(Alias::new(Self::table_name()))
					.and_where(Expr::col("state_hash").eq(Expr::value(state)))
					.to_owned(),
			)
			.await?
			.ok_or(Error::Unauthorized)?;
			Self::objects()
				.filter(Self::field_state_hash().eq(row.state_hash.clone()))
				.delete_with_conn(tx)
				.await?;
			Ok(row)
		})
		.await
	}
}

impl DashboardIdentity {
	/// Serialize profile and session-status writers with each other. These
	/// writers leave the identity key and its Run authority intact. Identity
	/// Disablement takes FOR UPDATE and still waits for Run authority leases.
	async fn lock_sign_in_row(
		tx: &mut AtomicTransaction,
		filter: SimpleExpr,
	) -> Result<Option<Self>> {
		let query = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new(Self::table_name()))
			.and_where(filter)
			.to_owned();
		let lock_started = Instant::now();
		let row = crate::database::lock_order::query_optional(
			tx,
			crate::database::lock_order::LockResource::DashboardIdentities,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			None,
			query,
			None,
		)
		.await?;
		tracing::debug!(
			wait_ms = lock_started.elapsed().as_millis() as u64,
			"dashboard identity sign-in write lock acquired"
		);
		let Some(row) = row else { return Ok(None) };
		let id = row.try_get::<Uuid>("id")?;
		Ok(Some(Self::find(tx, id).await?))
	}

	pub(crate) async fn register(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		sign_in: &aidash_domain::identity::dashboard::SignIn,
	) -> Result<Self> {
		Self::register_source(outside, db, sign_in, Uuid::new_v4()).await
	}

	/// Preserve the authentication server's original source UUID. Existing
	/// issuer/subject rows are never re-keyed during the common-auth cutover.
	#[tracing::instrument(skip_all)]
	pub(crate) async fn register_source(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		sign_in: &aidash_domain::identity::dashboard::SignIn,
		source_id: Uuid,
	) -> Result<Self> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let now = database_time(tx).await?;
			let issuer = &sign_in.issuer;
			let subject = &sign_in.subject;
			let (sql, values) = Query::insert()
				.into_table(Alias::new(Self::table_name()))
				.columns(
					[
						"id",
						"issuer",
						"subject",
						"last_valid_at",
						"verified_email",
						"display_name",
						"display_observed_at",
					]
					.map(Alias::new),
				)
				.values_panic([
					IntoValue::into_value(source_id),
					IntoValue::into_value(issuer.clone()),
					IntoValue::into_value(subject.clone()),
					IntoValue::into_value(now),
					IntoValue::into_value(sign_in.verified_email.clone()),
					IntoValue::into_value(sign_in.display_name.clone()),
					IntoValue::into_value(now),
				])
				.on_conflict(
					OnConflict::columns(["issuer", "subject"])
						.do_nothing()
						.to_owned(),
				)
				.build(PostgresQueryBuilder);
			TransactionExecutor::execute(tx, &sql, convert_values(values)).await?;
			let mut identity = Self::lock_sign_in_row(
				tx,
				Expr::col("issuer")
					.eq(Expr::value(issuer.clone()))
					.and(Expr::col("subject").eq(Expr::value(subject.clone()))),
			)
			.await?
			.ok_or_else(|| Error::NotFound("identity".into()))?;
			// Under the identity lock. Display Erasure is permanent, so an erased
			// External Identity never records Display Attributes again. A disabled
			// one has no retention basis and its sign-in is rejected, so it neither
			// records them nor refreshes their recent-sign-in retention.
			if identity.display_erased_at.is_none() && identity.disabled_at.is_none() {
				identity.verified_email = sign_in.verified_email.clone();
				identity.display_name = sign_in.display_name.clone();
				identity.display_observed_at = Some(now);
				let fields: Vec<FieldAssignment> = vec![
					(
						Self::field_verified_email(),
						identity.verified_email.clone(),
					)
						.into(),
					(Self::field_display_name(), identity.display_name.clone()).into(),
					(
						Self::field_display_observed_at(),
						identity.display_observed_at,
					)
						.into(),
				];
				Self::objects()
					.filter(Self::field_id().eq(identity.id))
					.update_fields_with_conn(tx, fields)
					.await?;
			}
			// End old requests before exposing refreshed claims. Display retention
			// keeps this sign-in's claims because it began after those requests.
			DashboardRegistrationRequest::objects()
				.filter(DashboardRegistrationRequest::field_identity_id().eq(identity.id))
				.filter(DashboardRegistrationRequest::field_status().eq("pending"))
				.filter(DashboardRegistrationRequest::field_expires_at().lte(now))
				.update_fields_with_conn(
					tx,
					[(
						DashboardRegistrationRequest::field_status(),
						"expired".to_owned(),
					)],
				)
				.await?;
			Ok(identity)
		})
		.await
	}

	pub(crate) async fn record_valid(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		id: Uuid,
		checked_at: DateTime<Utc>,
		valid_since: Option<DateTime<Utc>>,
	) -> Result<()> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let mut row = Self::lock_sign_in_row(tx, Expr::col("id").eq(Expr::value(id)))
				.await?
				.ok_or_else(|| {
					Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
				})?;
			if row.disabled_at.is_some() {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			row.last_valid_at = Some(
				row.last_valid_at
					.map_or(checked_at, |last| last.max(checked_at)),
			);
			row.valid_since = match (row.valid_since, valid_since) {
				(Some(previous), Some(current)) => Some(previous.max(current)),
				(previous, current) => previous.or(current),
			};
			let timestamps = [
				(Self::field_last_valid_at(), row.last_valid_at),
				(Self::field_valid_since(), row.valid_since),
			];
			Self::objects()
				.filter(Self::field_id().eq(id))
				.update_fields_with_conn(tx, timestamps)
				.await?;
			if let Some(since) = row.valid_since {
				let revoked_at = database_time(tx).await?;
				DashboardSession::objects()
					.filter(DashboardSession::field_identity_id().eq(id))
					.filter(DashboardSession::field_revoked_at().is_null())
					.filter(DashboardSession::field_auth_time().lt(Some(since)))
					.update_fields_with_conn(
						tx,
						[(DashboardSession::field_revoked_at(), Some(revoked_at))],
					)
					.await?;
			}
			Ok(())
		})
		.await
	}

	pub(crate) async fn disable_if_current(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		id: Uuid,
		checked_at: Option<DateTime<Utc>>,
	) -> Result<bool> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			Self::disable_current_in(tx, id, checked_at).await
		})
		.await
	}

	pub(crate) async fn disable_current_in(
		tx: &mut AtomicTransaction,
		id: Uuid,
		checked_at: Option<DateTime<Utc>>,
	) -> Result<bool> {
		let row = crate::database::lock_order::queries::query_optional_model::<Self>(
			tx,
			crate::database::lock_order::LockResource::DashboardIdentities,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_owned(),
		)
		.await?;
		let Some(row) = row else {
			return Ok(false);
		};
		if row.disabled_at.is_some()
			|| checked_at
				.is_some_and(|checked| row.last_valid_at.is_some_and(|last| last > checked))
		{
			return Ok(false);
		}
		let now = database_time(tx).await?;
		Self::objects()
			.filter(Self::field_id().eq(id))
			.update_fields_with_conn(tx, [(Self::field_disabled_at(), Some(now))])
			.await?;
		DashboardSession::objects()
			.filter(DashboardSession::field_identity_id().eq(id))
			.filter(DashboardSession::field_revoked_at().is_null())
			.update_fields_with_conn(tx, [(DashboardSession::field_revoked_at(), Some(now))])
			.await?;
		Ok(true)
	}

	/// Identities with a live session or a Run still in progress in any Tenant.
	pub(crate) async fn active(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		idle_seconds: i64,
	) -> Result<Vec<Self>> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::IdentityStatus);
		db.atomic_with(outside, &scope, async |tx| {
			let now = database_time(tx).await?;
			DashboardSession::objects()
				.filter(DashboardSession::field_expires_at().lte(now))
				.delete_with_conn(tx)
				.await?;
			let sessions = Query::select()
				.column((Alias::new("s"), Alias::new("id")))
				.from_as(Alias::new(DashboardSession::table_name()), Alias::new("s"))
				.and_where(
					Expr::col((Alias::new("s"), Alias::new("identity_id")))
						.equals((Alias::new(Self::table_name()), Alias::new("id"))),
				)
				.and_where(Expr::col((Alias::new("s"), Alias::new("revoked_at"))).is_null())
				.and_where(
					Expr::col((Alias::new("s"), Alias::new("expires_at"))).gt(Expr::value(now)),
				)
				.and_where(
					Expr::col((Alias::new("s"), Alias::new("last_activity_at")))
						.gt(SimpleExpr::CustomWithExpr("clock_timestamp()-make_interval(secs => coalesce(s.desktop_idle_seconds::double precision,?))".into(), vec![Expr::value(idle_seconds as f64).into()])),
				)
				.to_owned();
			let runs = Query::select()
				.column((Alias::new("o"), Alias::new("run_id")))
				.from_as(Alias::new("dashboard_execution_origins"), Alias::new("o"))
				.join(
					JoinType::InnerJoin,
					TableRef::table_alias(Alias::new("task_executions"), Alias::new("r")),
					Expr::col((Alias::new("o"), Alias::new("run_id")))
						.equals((Alias::new("r"), Alias::new("id"))),
				)
				.and_where(
					Expr::col((Alias::new("o"), Alias::new("identity_id")))
						.equals((Alias::new(Self::table_name()), Alias::new("id"))),
				)
				.and_where(
					Expr::col((Alias::new("r"), Alias::new("phase"))).is_not_in([
						"COMPLETED",
						"FAILED",
						"CANCELLED",
					]),
				)
				.to_owned();
			let (sql, values) = Query::select()
				.column(Alias::new("id"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col(Alias::new("disabled_at")).is_null())
				.and_where(
					Condition::any()
						.add(Expr::exists(sessions))
						.add(Expr::exists(runs)),
				)
				.build(PostgresQueryBuilder);
			let ids = TransactionExecutor::fetch_all(tx, &sql, convert_values(values))
				.await?
				.into_iter()
				.map(|row| row.get::<Uuid>("id").map_err(FrameworkError::from))
				.collect::<StdResult<Vec<_>, _>>()?;
			if ids.is_empty() {
				return Ok(vec![]);
			}
			Ok(Self::objects()
				.filter(Self::field_id().is_in(ids))
				.all_with_db(tx)
				.await?)
		})
		.await
	}
}

impl DashboardSession {
	pub(crate) async fn from_token<E: OrmExecutor>(
		db: &mut E,
		token_hash: Vec<u8>,
	) -> Result<Self> {
		Self::objects()
			.filter(Self::field_token_hash().eq(token_hash))
			.all_with_db(db)
			.await?
			.pop()
			.ok_or(Error::Unauthorized)
	}

	/// Rereads a session by id, which stays stable across desktop access-token rotation.
	pub(crate) async fn find<E: OrmExecutor>(db: &mut E, id: Uuid) -> Result<Self> {
		Self::objects()
			.filter(Self::field_id().eq(id))
			.all_with_db(db)
			.await?
			.pop()
			.ok_or(Error::Unauthorized)
	}

	#[tracing::instrument(skip_all)]
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
	pub(crate) async fn start(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		identity: Uuid,
		hashes: (Vec<u8>, Vec<u8>),
		provider_sid: Option<String>,
		auth_time: DateTime<Utc>,
		lifetime: i64,
		previous: Option<Vec<u8>>,
	) -> Result<()> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			// Session creation does not change identity state. Share the row with
			// existing requests, while still serializing with disable and logout-all.
			let lock_started = Instant::now();
			let identity_row = crate::database::lock_order::query_optional(
				tx,
				crate::database::lock_order::LockResource::DashboardIdentities,
				vec![crate::database::lock_order::LockKey::Uuid(identity)],
				crate::database::lock_order::LockMode::Share,
				None,
				Query::select()
					.columns(["disabled_at", "valid_since"].map(Alias::new))
					.from(Alias::new(DashboardIdentity::table_name()))
					.and_where(Expr::col("id").eq(Expr::value(identity)))
					.to_owned(),
				None,
			)
			.await?
			.ok_or_else(|| {
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::AuthorityChanged)
			})?
			.into_inner();
			tracing::debug!(
				wait_ms = lock_started.elapsed().as_millis() as u64,
				"dashboard identity session lock acquired"
			);
			let state = QueryRow::from_backend_row(identity_row).data;
			let disabled: Option<DateTime<Utc>> =
				serde_json::from_value(state["disabled_at"].clone())?;
			let valid_since = serde_json::from_value(state["valid_since"].clone())?;
			if disabled.is_some()
				|| aidash_domain::identity::dashboard::session_revoked(auth_time, valid_since)
			{
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::ActorNotAllowed,
				));
			}
			let now = database_time(tx).await?;
			if let Some(previous) = previous {
				Self::objects()
					.filter(Self::field_token_hash().eq(previous))
					.filter(Self::field_revoked_at().is_null())
					.update_fields_with_conn(tx, [(Self::field_revoked_at(), Some(now))])
					.await?;
			}
			let session = Self::build()
				.id(Uuid::new_v4())
				.identity(identity)
				.token_hash(hashes.0)
				.csrf_hash(hashes.1)
				.provider_sid(provider_sid)
				.created_at(now)
				.auth_time(Some(auth_time))
				.last_activity_at(now)
				.expires_at(now + Duration::seconds(lifetime))
				.revoked_at(None)
				.desktop(false)
				.desktop_idle_seconds(None)
				.access_expires_at(None)
				.finish();
			Self::objects().create_with_conn(tx, &session).await?;
			Ok(())
		})
		.await
	}

	pub(crate) async fn revoke(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		id: Uuid,
		all_for_identity: bool,
	) -> Result<()> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			if all_for_identity {
				crate::database::lock_order::query_one(
					tx,
					crate::database::lock_order::LockResource::DashboardIdentities,
					vec![crate::database::lock_order::LockKey::Uuid(id)],
					crate::database::lock_order::LockMode::Update,
					None,
					Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("dashboard_identities"))
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.to_owned(),
				)
				.await?;
			}
			let now = database_time(tx).await?;
			let mut rows = Self::objects().filter(Self::field_revoked_at().is_null());
			rows = if all_for_identity {
				rows.filter(Self::field_identity_id().eq(id))
			} else {
				rows.filter(Self::field_id().eq(id))
			};
			rows.update_fields_with_conn(tx, [(Self::field_revoked_at(), Some(now))])
				.await?;
			Ok(())
		})
		.await
	}

	/// Keep the request's browser session in the same native authority transaction.
	pub(crate) async fn require_current(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		identity: Uuid,
		provider_session: Option<Uuid>,
		idle_seconds: i64,
		access_expires_at: Option<DateTime<Utc>>,
	) -> Result<()> {
		let mut current = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("identity_id").eq(Expr::value(identity)))
			.and_where(Expr::col("revoked_at").is_null())
			.and_where(
				reinhardt::query::SimpleExpr::from(Expr::col("expires_at"))
					.gt(Expr::cust("clock_timestamp()")),
			)
			.and_where(
				reinhardt::query::SimpleExpr::from(Expr::col("last_activity_at")).gt(Expr::cust(
					"clock_timestamp()",
				)
				.sub(
					reinhardt::query::SimpleExpr::from(Expr::value(idle_seconds))
						.mul(Expr::cust("interval '1 second'")),
				)),
			)
			.to_owned();
		if let Some(sid) = provider_session {
			current.and_where(Expr::col("provider_sid").eq(Expr::value(sid.to_string())));
		}
		if let Some(expires) = access_expires_at {
			current.and_where(Expr::value(expires).gt(Expr::cust("clock_timestamp()")));
		}
		if crate::database::lock_order::query_optional(
			tx,
			crate::database::lock_order::LockResource::DashboardSessions,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Share,
			None,
			current,
			None,
		)
		.await?
		.is_none()
		{
			return Err(Error::Unauthorized);
		}
		Ok(())
	}

	pub(crate) async fn record_activity(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		id: Uuid,
	) -> Result<()> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let now = database_time(tx).await?;
			Self::objects()
				.filter(Self::field_id().eq(id))
				.update_fields_with_conn(tx, [(Self::field_last_activity_at(), now)])
				.await?;
			Ok(())
		})
		.await
	}
}

impl DashboardLogoutToken {
	pub(crate) async fn revoke_sessions(
		outside: &mut aidash_application::OutsideTx,
		db: &Pool,
		issuer: &str,
		subject: Option<&str>,
		sid: Option<&str>,
		jti: Vec<u8>,
		expires_at: DateTime<Utc>,
	) -> Result<()> {
		db.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			let now = database_time(tx).await?;
			Self::objects()
				.filter(Self::field_expires_at().lt(now - Duration::seconds(30)))
				.delete_with_conn(tx)
				.await?;
			let (sql, values) = Query::insert()
				.into_table(Alias::new(Self::table_name()))
				.columns(["jti_hash", "expires_at"].map(Alias::new))
				.values_panic([
					IntoValue::into_value(jti),
					IntoValue::into_value(expires_at),
				])
				.on_conflict(OnConflict::columns(["jti_hash"]).do_nothing().to_owned())
				.build(PostgresQueryBuilder);
			if TransactionExecutor::execute(tx, &sql, convert_values(values))
				.await?
				.rows_affected
				!= 1
			{
				return Err(Error::Invalid("replayed logout token".into()));
			}
			let mut identities = Query::select();
			identities
				.column(Alias::new("id"))
				.from(Alias::new(DashboardIdentity::table_name()))
				.and_where(
					Expr::col(Alias::new("issuer")).eq(reinhardt::query::Expr::value(issuer)),
				);
			if let Some(subject) = subject {
				identities.and_where(
					Expr::col(Alias::new("subject")).eq(reinhardt::query::Expr::value(subject)),
				);
			}
			if let Some(session_id) = sid
				&& subject.is_none()
			{
				let sessions = Query::select()
					.column(Alias::new("identity_id"))
					.from(Alias::new("dashboard_sessions"))
					.and_where(Expr::col("provider_sid").eq(Expr::value(session_id)))
					.to_owned();
				identities.and_where(Expr::col("id").in_subquery(sessions));
			}
			let mut lock = identities.clone();
			lock.order_by(Alias::new("id"), reinhardt::query::Order::Asc);
			crate::database::lock_order::query_all(
				tx,
				crate::database::lock_order::LockResource::DashboardIdentities,
				vec![crate::database::lock_order::LockKey::All],
				crate::database::lock_order::LockMode::Update,
				None,
				lock,
				None,
				Some("id"),
			)
			.await?;
			let mut update = Query::update();
			update
				.table(Alias::new(DashboardSession::table_name()))
				.value(Alias::new("revoked_at"), now)
				.and_where(Expr::col(Alias::new("revoked_at")).is_null())
				.and_where(Expr::col(Alias::new("identity_id")).in_subquery(identities.to_owned()));
			if let Some(sid) = sid {
				update.and_where(
					Expr::col(Alias::new("provider_sid")).eq(reinhardt::query::Expr::value(sid)),
				);
			}
			let (sql, values) = update.build(PostgresQueryBuilder);
			TransactionExecutor::execute(tx, &sql, convert_values(values)).await?;
			Ok(())
		})
		.await
	}
}

use reinhardt::query::IntoValue;
