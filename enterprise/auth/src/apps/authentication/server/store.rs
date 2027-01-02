// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Primary-backed ORM persistence. Lifecycle mutations use one transaction lock.
use crate::models::*;
use aidash_application::{Error, Result};
use aidash_domain::accounts::{Account, ExternalIdentity, FreshProof, ProductSession};
use aidash_domain::identity::dashboard::SignIn;
use chrono::{DateTime, Utc};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::db::{
	backends::{
		AdvisoryKey, AdvisoryLockExt, AdvisoryLockMode, DatabaseConnection, PostgresBackend,
		TransactionExecutor,
	},
	orm::{DatabaseConnectionLease, Json, Model},
};
use reinhardt::query::{
	Alias, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use serde::{Serialize, de::DeserializeOwned};
use std::sync::Arc;
use uuid::Uuid;

pub(crate) fn unavailable(_: impl std::fmt::Display) -> Error {
	Error::Unavailable("authentication persistence unavailable".into())
}
/// A temporary database failure stays typed so callers answer 503 with
/// `Retry-After`; anything else keeps the redacted message. This copies the
/// Community server's classification (`server/src/error.rs`) instead of
/// depending on the server crate (#787).
pub(crate) fn database_failure(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	use reinhardt::core::exception::DatabaseErrorKind;
	let error: reinhardt::core::exception::Error = error.into();
	let temporary = error.database_error().is_some_and(|database| {
		matches!(
			database.kind(),
			DatabaseErrorKind::Connection | DatabaseErrorKind::Timeout
		) || database.code().is_some_and(|code| {
			code.starts_with("08")
				|| matches!(
					code,
					"40001"
						| "40P01" | "53300"
						| "55P03" | "57014"
						| "57P01" | "57P02"
						| "57P03" | "A3301"
				)
		})
	});
	if temporary {
		Error::TemporaryDatabase(Box::new(error))
	} else {
		unavailable(error)
	}
}
pub(crate) fn encode(value: &impl Serialize) -> Result<serde_json::Value> {
	Ok(serde_json::to_value(value)?)
}
pub(crate) fn decode<T: DeserializeOwned>(value: serde_json::Value) -> Result<T> {
	Ok(serde_json::from_value(value)?)
}

#[derive(Clone)]
pub struct Store {
	pub(crate) connection: DatabaseConnection,
	pub(crate) pool: sqlx::PgPool,
	refresh_locks: DatabaseConnection,
}
/// Match the Community server's connection limits (ADR 0113): the same statement
/// limit, and a server that notices a vanished client within about 30 s.
pub fn with_connection_limits(
	options: sqlx::postgres::PgConnectOptions,
) -> std::result::Result<sqlx::postgres::PgConnectOptions, std::num::ParseIntError> {
	let seconds = match std::env::var("AIDASH_DATABASE_STATEMENT_TIMEOUT_SECONDS") {
		Ok(value) => value.parse::<u64>()?,
		Err(_) => 300,
	};
	let options = options.options([
		("tcp_keepalives_idle", "15"),
		("tcp_keepalives_interval", "5"),
		("tcp_keepalives_count", "3"),
		("tcp_user_timeout", "30000"),
	]);
	Ok(if seconds > 0 {
		options.options([("statement_timeout", format!("{seconds}s").as_str())])
	} else {
		options
	})
}

/// SQLx tests a returned connection with no time limit of its own, so a server
/// that stopped answering would keep the pool slot.
pub fn released_within_limit(
	options: sqlx::postgres::PgPoolOptions,
) -> sqlx::postgres::PgPoolOptions {
	options.after_release(|connection, _| {
		Box::pin(async move {
			use sqlx::Connection as _;
			tokio::time::timeout(std::time::Duration::from_secs(5), connection.ping())
				.await
				.map_err(|_| sqlx::Error::PoolTimedOut)??;
			Ok(true)
		})
	})
}

#[derive(Debug)]
struct AtomicFailure(Error);

impl std::fmt::Display for AtomicFailure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		self.0.fmt(f)
	}
}

impl std::error::Error for AtomicFailure {}

impl From<reinhardt::core::exception::Error> for AtomicFailure {
	fn from(error: reinhardt::core::exception::Error) -> Self {
		Self(database_failure(error))
	}
}

async fn acquire_primary_scope(tx: &mut dyn TransactionExecutor) -> Result<()> {
	// All authentication lifecycle updates and admissions share a primary lock.
	// This is deliberately coarse initially: completed stops cannot race a stale
	// replica read, first association, proof consumption or session creation.
	tx.advisory_lock(
		&AdvisoryKey::from_i64(7_100_338),
		AdvisoryLockMode::Exclusive,
	)
	.await
	.map_err(database_failure)?;
	let (sql, args) = Query::select()
		.expr_as(
			SimpleExpr::FunctionCall(Alias::new("pg_is_in_recovery").into_iden(), vec![]),
			Alias::new("standby"),
		)
		.build(PostgresQueryBuilder);
	let row = tx
		.fetch_one(&sql, convert_values(args))
		.await
		.map_err(database_failure)?;
	if row.data.get("standby") != Some(&reinhardt::db::backends::QueryValue::Bool(false)) {
		return Err(Error::Unavailable(
			"authentication requires the writable primary".into(),
		));
	}
	Ok(())
}

impl Store {
	pub fn from_pool(pool: sqlx::PgPool) -> Self {
		// A refresh retains its family lock while using the lifecycle/OAuth pool.
		// Keep lock holders and waiters off that pool so they cannot exhaust it.
		let refresh_pool = released_within_limit(sqlx::postgres::PgPoolOptions::new())
			.max_connections(pool.options().get_max_connections())
			.connect_lazy_with(pool.connect_options().as_ref().clone());
		Self {
			connection: DatabaseConnection::new(Arc::new(PostgresBackend::new(pool.clone()))),
			pool,
			refresh_locks: DatabaseConnection::new(Arc::new(PostgresBackend::new(refresh_pool))),
		}
	}
	#[allow(clippy::disallowed_methods)] // This service owns an isolated schema and contains no Workspace data.
	pub(crate) async fn scope(&self) -> Result<AuthScope> {
		let mut tx = self.connection.begin().await.map_err(database_failure)?;
		acquire_primary_scope(tx.as_mut()).await?;
		Ok(AuthScope { tx })
	}
	#[allow(clippy::disallowed_methods)] // The refresh-family lock is confined to this service-owned schema.
	pub(crate) async fn refresh_lock(&self, raw: &str) -> Result<Box<dyn TransactionExecutor>> {
		use sha2::{Digest, Sha256};
		let hash = Sha256::digest(raw.as_bytes());
		let key = i32::from_be_bytes(hash[..4].try_into().expect("four hash bytes"));
		let mut tx = self.refresh_locks.begin().await.map_err(database_failure)?;
		tx.as_mut()
			.advisory_lock(
				&AdvisoryKey::pair(71_003_339, key),
				AdvisoryLockMode::Exclusive,
			)
			.await
			.map_err(database_failure)?;
		Ok(tx)
	}
	#[allow(clippy::disallowed_methods)] // This service owns an isolated schema and contains no Workspace data.
	pub async fn purge_expired(&self) -> Result<()> {
		let now = Utc::now().timestamp();
		let lease =
			DatabaseConnectionLease::register(self.connection.clone()).map_err(database_failure)?;
		lease
			.handle()
			.atomic(async |tx| -> std::result::Result<(), AtomicFailure> {
				acquire_primary_scope(tx).await.map_err(AtomicFailure)?;
				FlowRecord::objects()
					.filter(FlowRecord::field_expires_at().lt(now))
					.delete_with_conn(tx)
					.await?;
				ProofRecord::objects()
					.filter(ProofRecord::field_expires_at().lt(now))
					.delete_with_conn(tx)
					.await?;
				TokenBinding::objects()
					.filter(TokenBinding::field_expires_at().lt(now))
					.delete_with_conn(tx)
					.await?;
				RefreshResponse::objects()
					.filter(RefreshResponse::field_expires_at().lt(now))
					.delete_with_conn(tx)
					.await?;
				SessionRecord::objects()
					.filter(SessionRecord::field_expires_at().lt(now))
					.delete_with_conn(tx)
					.await?;
				EphemeralProfile::objects()
					.filter(EphemeralProfile::field_expires_at().lt(now))
					.delete_with_conn(tx)
					.await?;
				RateLimit::objects()
					.filter(RateLimit::field_minute().lt(now / 60 - 2))
					.delete_with_conn(tx)
					.await?;
				Ok(())
			})
			.await
			.map_err(|failure| failure.0)?;
		// Reinhardt's purge helpers return a string, so a temporary failure here
		// is not typed; the next pass retries it (#787, reinhardt-web#6899).
		reinhardt::auth::oauth2_server::PostgresOAuthStore::new(self.pool.clone())
			.purge_expired(now)
			.await
			.map_err(unavailable)?;
		reinhardt::auth::oidc_op::PostgresOidcStore::new(self.pool.clone())
			.purge_expired(now)
			.await
			.map_err(unavailable)?;
		Ok(())
	}
	pub async fn migrate(&self) -> Result<()> {
		let mut executor =
			reinhardt::db::migrations::DatabaseMigrationExecutor::new(self.connection.clone());
		executor
			.apply_migrations(&crate::migrations::migrations())
			.await
			.map_err(unavailable)?;
		Ok(())
	}
}

pub(crate) struct AuthScope {
	tx: Box<dyn TransactionExecutor>,
}
impl AuthScope {
	pub(crate) fn executor(&mut self) -> &mut (dyn TransactionExecutor + 'static) {
		self.tx.as_mut()
	}
	pub(crate) async fn identity_by_source(
		&mut self,
		issuer: &str,
		subject: &str,
	) -> Result<Option<ExternalIdentity>> {
		IdentityRecord::objects()
			.filter(IdentityRecord::field_issuer().eq(issuer.to_owned()))
			.filter(IdentityRecord::field_subject().eq(subject.to_owned()))
			.select_for_update()
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop()
			.map(|row| decode(row.document.0))
			.transpose()
	}
	pub(crate) async fn observe_source(
		&mut self,
		identity: Uuid,
		valid_since: Option<DateTime<Utc>>,
	) -> Result<()> {
		let old = SourceObservation::objects()
			.filter(SourceObservation::field_identity_id().eq(identity))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop();
		let maximum = old.as_ref().and_then(|v| v.valid_since).max(valid_since);
		let row = SourceObservation {
			identity_id: identity,
			valid_since: maximum,
		};
		if old.is_some() {
			SourceObservation::objects()
				.save_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		} else {
			SourceObservation::objects()
				.insert_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		}
		if let Some(since) = maximum {
			let sessions = SessionRecord::objects()
				.filter(SessionRecord::field_identity_id().eq(identity))
				.all_with_executor(self.executor())
				.await
				.map_err(database_failure)?;
			for row in sessions {
				let mut session: ProductSession = decode(row.document.0)?;
				if session.issued_at < since && session.revoked_at.is_none() {
					session.revoked_at = Some(Utc::now());
					self.save_session(&session).await?;
				}
			}
		}
		Ok(())
	}
	pub(crate) async fn session_kind(&mut self, id: Uuid) -> Result<Option<String>> {
		Ok(SessionRecord::objects()
			.filter(SessionRecord::field_id().eq(id))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop()
			.map(|row| row.session_kind))
	}
	pub(crate) async fn mark_desktop(&mut self, id: Uuid) -> Result<()> {
		let mut row = SessionRecord::objects()
			.filter(SessionRecord::field_id().eq(id))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop()
			.ok_or(Error::Unauthorized)?;
		row.session_kind = "desktop".into();
		SessionRecord::objects()
			.save_with_executor(self.executor(), &row)
			.await
			.map_err(database_failure)?;
		Ok(())
	}

	pub(crate) async fn put_proof(&mut self, proof: &FreshProof) -> Result<()> {
		ProofRecord::objects()
			.insert_with_executor(
				self.executor(),
				&ProofRecord {
					id: proof.id,
					expires_at: proof.expires_at.timestamp(),
					document: Json(encode(proof)?),
				},
			)
			.await
			.map_err(database_failure)?;
		Ok(())
	}
	/// Only the verified upstream SignIn at this proof's exact source may supply
	/// display metadata. A client assertion or another linked identity cannot.
	pub(crate) async fn put_proof_profile(
		&mut self,
		proof: &FreshProof,
		sign_in: &SignIn,
	) -> Result<()> {
		let identity = self
			.identity(proof.identity_id)
			.await?
			.ok_or(Error::Unauthorized)?;
		if identity.issuer != sign_in.issuer
			|| identity.subject != sign_in.subject
			|| proof.authenticated_at != sign_in.auth_time
			|| sign_in
				.verified_email
				.as_ref()
				.is_some_and(|value| value.is_empty() || value.len() > 320)
			|| sign_in
				.display_name
				.as_ref()
				.is_some_and(|value| value.is_empty() || value.len() > 512)
		{
			return Err(Error::Unauthorized);
		}
		EphemeralProfile::objects()
			.insert_with_executor(
				self.executor(),
				&EphemeralProfile {
					id: proof.id,
					identity_id: proof.identity_id,
					kind: "proof".into(),
					auth_time: proof.authenticated_at.timestamp(),
					expires_at: proof.expires_at.timestamp(),
					verified_email: sign_in.verified_email.clone(),
					display_name: sign_in.display_name.clone(),
				},
			)
			.await
			.map_err(database_failure)?;
		Ok(())
	}
	pub(crate) async fn copy_profile(
		&mut self,
		owner: Uuid,
		kind: &str,
		target: &ProductSession,
	) -> Result<()> {
		let Some(mut profile) = self.profile(owner).await? else {
			return Ok(());
		};
		if profile.identity_id != target.identity_id
			|| profile.auth_time != target.issued_at.timestamp()
			|| profile.kind != kind
		{
			return Err(Error::Unauthorized);
		}
		if profile.expires_at <= Utc::now().timestamp() {
			return Ok(());
		}
		profile.id = target.id;
		profile.kind = "session".into();
		profile.expires_at = target.absolute_expires_at.timestamp();
		EphemeralProfile::objects()
			.insert_with_executor(self.executor(), &profile)
			.await
			.map_err(database_failure)?;
		Ok(())
	}
	pub(crate) async fn session_profile(
		&mut self,
		session: &ProductSession,
	) -> Result<Option<EphemeralProfile>> {
		let Some(profile) = self.profile(session.id).await? else {
			return Ok(None);
		};
		if profile.identity_id != session.identity_id
			|| profile.auth_time != session.issued_at.timestamp()
			|| profile.kind != "session"
			|| profile.expires_at > session.absolute_expires_at.timestamp()
		{
			return Err(Error::Unauthorized);
		}
		Ok((profile.expires_at > Utc::now().timestamp()).then_some(profile))
	}
	async fn profile(&mut self, id: Uuid) -> Result<Option<EphemeralProfile>> {
		Ok(EphemeralProfile::objects()
			.filter(EphemeralProfile::field_id().eq(id))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop())
	}
	pub(crate) async fn flow<T: DeserializeOwned>(
		&mut self,
		id: Uuid,
		browser: &str,
	) -> Result<Option<T>> {
		FlowRecord::objects()
			.filter(FlowRecord::field_id().eq(id))
			.filter(FlowRecord::field_browser_digest().eq(browser.to_owned()))
			.select_for_update()
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop()
			.map(|row| decode(row.document.0))
			.transpose()
	}
	pub(crate) async fn save_flow(
		&mut self,
		id: Uuid,
		browser: &str,
		value: &impl Serialize,
	) -> Result<()> {
		let document = encode(value)?;
		let expires_at = document
			.get("expires_at")
			.and_then(|v| v.as_str())
			.and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok())
			.map(|v| v.timestamp());
		let row = FlowRecord {
			id,
			browser_digest: browser.into(),
			expires_at,
			document: Json(document),
		};
		let exists = !FlowRecord::objects()
			.filter(FlowRecord::field_id().eq(id))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.is_empty();
		if exists {
			FlowRecord::objects()
				.save_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		} else {
			FlowRecord::objects()
				.insert_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		}
		Ok(())
	}
	pub(crate) async fn bind(
		&mut self,
		digest: String,
		session_id: Uuid,
		kind: &str,
	) -> Result<()> {
		let session = self.session(session_id).await?.ok_or(Error::Unauthorized)?;
		let expires_at = match kind {
			"code" => Utc::now().timestamp() + 300,
			"access" => Utc::now().timestamp() + 3600,
			_ => session.absolute_expires_at.timestamp(),
		};
		let row = TokenBinding {
			digest,
			session_id,
			kind: kind.into(),
			expires_at,
		};
		if kind == "sso"
			&& !TokenBinding::objects()
				.filter(TokenBinding::field_digest().eq(row.digest.clone()))
				.all_with_executor(self.executor())
				.await
				.map_err(database_failure)?
				.is_empty()
		{
			TokenBinding::objects()
				.save_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		} else {
			TokenBinding::objects()
				.insert_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		}
		Ok(())
	}
	pub(crate) async fn binding(&mut self, digest: String, kind: &str) -> Result<Option<Uuid>> {
		Ok(TokenBinding::objects()
			.filter(TokenBinding::field_digest().eq(digest))
			.filter(TokenBinding::field_kind().eq(kind.to_owned()))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop()
			.map(|row| row.session_id))
	}
	pub(crate) async fn refresh_response<T: DeserializeOwned>(
		&mut self,
		digest: &str,
	) -> Result<Option<T>> {
		RefreshResponse::objects()
			.filter(RefreshResponse::field_digest().eq(digest.to_owned()))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop()
			.map(|row| decode(row.document.0))
			.transpose()
	}
	pub(crate) async fn save_refresh_response(
		&mut self,
		digest: &str,
		value: &impl Serialize,
	) -> Result<()> {
		let exists = !RefreshResponse::objects()
			.filter(RefreshResponse::field_digest().eq(digest.to_owned()))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.is_empty();
		let document = encode(value)?;
		let expires_at = document
			.get("expires_at")
			.and_then(|v| v.as_i64())
			.ok_or_else(|| Error::Invalid("refresh response expiry missing".into()))?;
		let row = RefreshResponse {
			digest: digest.into(),
			expires_at,
			document: Json(document),
		};
		if exists {
			RefreshResponse::objects()
				.save_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		} else {
			RefreshResponse::objects()
				.insert_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		}
		Ok(())
	}
	pub(crate) async fn rate_limit(&mut self, bucket: &str, limit: i64) -> Result<bool> {
		let minute = Utc::now().timestamp() / 60;
		let row = RateLimit::objects()
			.filter(RateLimit::field_bucket().eq(bucket.to_owned()))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop();
		let mut current = row.unwrap_or(RateLimit {
			bucket: bucket.into(),
			minute,
			attempts: 0,
		});
		let exists = current.attempts > 0;
		if current.minute != minute {
			current.minute = minute;
			current.attempts = 0;
		}
		current.attempts += 1;
		if exists {
			RateLimit::objects()
				.save_with_executor(self.executor(), &current)
				.await
				.map_err(database_failure)?;
		} else {
			RateLimit::objects()
				.insert_with_executor(self.executor(), &current)
				.await
				.map_err(database_failure)?;
		}
		Ok(current.attempts <= limit)
	}
	pub(crate) async fn account(&mut self, id: Uuid) -> Result<Option<Account>> {
		AccountRecord::objects()
			.filter(AccountRecord::field_id().eq(id))
			.select_for_update()
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop()
			.map(|row| decode(row.document.0))
			.transpose()
	}
	pub(crate) async fn identity(&mut self, id: Uuid) -> Result<Option<ExternalIdentity>> {
		IdentityRecord::objects()
			.filter(IdentityRecord::field_id().eq(id))
			.select_for_update()
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop()
			.map(|row| decode(row.document.0))
			.transpose()
	}
	pub(crate) async fn session(&mut self, id: Uuid) -> Result<Option<ProductSession>> {
		SessionRecord::objects()
			.filter(SessionRecord::field_id().eq(id))
			.select_for_update()
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop()
			.map(|row| decode(row.document.0))
			.transpose()
	}
	pub(crate) async fn save_account(&mut self, value: &Account) -> Result<()> {
		let exists = self.account(value.id).await?.is_some();
		let row = AccountRecord {
			id: value.id,
			document: Json(encode(value)?),
		};
		if exists {
			AccountRecord::objects()
				.save_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		} else {
			AccountRecord::objects()
				.insert_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		}
		Ok(())
	}
	pub(crate) async fn save_identity(&mut self, value: &ExternalIdentity) -> Result<()> {
		let existing = self.identity(value.id).await?;
		if let Some(old) = &existing
			&& (old.issuer != value.issuer
				|| old.subject != value.subject
				|| old.first_account.is_some() && old.first_account != value.first_account)
		{
			return Err(Error::Conflict(
				"historical identity association is immutable".into(),
			));
		}
		let row = IdentityRecord {
			id: value.id,
			issuer: value.issuer.clone(),
			subject: value.subject.clone(),
			document: Json(encode(value)?),
		};
		if existing.is_some() {
			IdentityRecord::objects()
				.save_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		} else {
			IdentityRecord::objects()
				.insert_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		}
		Ok(())
	}
	pub(crate) async fn save_session(&mut self, value: &ProductSession) -> Result<()> {
		let exists = self.session(value.id).await?.is_some();
		let session_kind = self.session_kind(value.id).await?.unwrap_or_else(|| {
			if value.client_id == "sso" {
				"sso"
			} else {
				"browser"
			}
			.into()
		});
		let row = SessionRecord {
			session_kind,
			id: value.id,
			expires_at: value.absolute_expires_at.timestamp(),
			account_id: value.account_id,
			identity_id: value.identity_id,
			document: Json(encode(value)?),
		};
		if exists {
			SessionRecord::objects()
				.save_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		} else {
			SessionRecord::objects()
				.insert_with_executor(self.executor(), &row)
				.await
				.map_err(database_failure)?;
		}
		Ok(())
	}
	pub(crate) async fn consume_proof(&mut self, id: Uuid) -> Result<Option<FreshProof>> {
		let row = ProofRecord::objects()
			.filter(ProofRecord::field_id().eq(id))
			.select_for_update()
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?
			.pop();
		if row.is_some() {
			ProofRecord::objects()
				.delete_with_executor(self.executor(), id)
				.await
				.map_err(database_failure)?;
		}
		row.map(|row| decode(row.document.0)).transpose()
	}
	pub(crate) async fn revoke_identity_sessions(
		&mut self,
		identity: Uuid,
		now: DateTime<Utc>,
	) -> Result<()> {
		let rows = SessionRecord::objects()
			.filter(SessionRecord::field_identity_id().eq(identity))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?;
		for row in rows {
			let mut value: ProductSession = decode(row.document.0)?;
			value.revoked_at = Some(now);
			self.save_session(&value).await?;
		}
		Ok(())
	}
	pub(crate) async fn revoke_account_sessions(
		&mut self,
		account: Uuid,
		now: DateTime<Utc>,
	) -> Result<()> {
		let rows = SessionRecord::objects()
			.filter(SessionRecord::field_account_id().eq(account))
			.all_with_executor(self.executor())
			.await
			.map_err(database_failure)?;
		for row in rows {
			let mut value: ProductSession = decode(row.document.0)?;
			value.revoked_at = Some(now);
			self.save_session(&value).await?;
		}
		Ok(())
	}
	pub(crate) async fn commit(self) -> Result<()> {
		self.tx.commit().await.map_err(database_failure)?;
		Ok(())
	}
}
