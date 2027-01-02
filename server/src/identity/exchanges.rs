//! Browser exchanges and sessions share one row. Commit consumption before
//! redeeming the authorization code, and only open it for the same issuer.
use super::*;
use crate::database::lock_order::{self, LockKey, LockResource, SortedIds, advisory_xact};
use crate::models::{Identities, McpClientSessions, McpProtocolSessions, OidcExchanges};
use aidash_application::sign_in::{Binding, Pending, Repository, Revocation, Session};
use aidash_domain::identity::dashboard::{Account, SignIn, session_revoked};
use reinhardt::query::AdvisoryKey;
use sha2::{Digest, Sha256};

// Serialize the first insert as well as updates when no row exists to lock yet.
pub(super) async fn serialize(
	tx: &mut AtomicTransaction,
	resource: LockResource,
	key: String,
) -> Result<()> {
	// Advisory arguments are literals in the generated SQL. Never send
	// an issuer or external subject as a literal.
	let digest = Sha256::digest(key.as_bytes());
	let id = i64::from_be_bytes(digest[..8].try_into().expect("SHA-256 prefix"));
	advisory_xact(tx, resource, LockKey::Int(id), &AdvisoryKey::from_i64(id)).await
}

fn account(row: &Identities) -> Account {
	Account {
		id: row.id,
		issuer: row.issuer.clone(),
		subject: row.subject.clone(),
		valid_since: row.valid_since,
		last_valid_at: row.last_valid_at,
		disabled_at: row.disabled_at,
	}
}

fn pending_row(p: Pending) -> OidcExchanges {
	OidcExchanges {
		id: p.id,
		state_hash: p.binding.state_hash.into(),
		browser_hash: p.binding.browser_hash.into(),
		issuer: p.issuer,
		nonce: p.nonce.expose_secret().to_owned(),
		pkce_verifier: p.pkce_verifier.expose_secret().to_owned(),
		callback_uri: p.callback_uri.to_string(),
		return_to: p.return_to,
		created_at: p.created_at,
		expires_at: p.expires_at,
		consumed_at: None,
		identity_id: None,
		auth_time: None,
		provider_session: None,
		session_token_hash: None,
		csrf_hash: None,
		session_expires_at: None,
		session_last_seen_at: None,
		session_ended_at: None,
	}
}

async fn lock_identities(
	tx: &mut AtomicTransaction,
	ids: impl IntoIterator<Item = Uuid>,
) -> Result<()> {
	lock_order::lock_rows::<lock_order::Identities, lock_order::Update>(tx, SortedIds::new(ids))
		.await
		.map(|_| ())
}

async fn lock_exchanges(
	tx: &mut AtomicTransaction,
	ids: impl IntoIterator<Item = Uuid>,
) -> Result<()> {
	lock_order::lock_rows::<lock_order::OidcExchanges, lock_order::Update>(tx, SortedIds::new(ids))
		.await
		.map(|_| ())
}

async fn identity(tx: &mut AtomicTransaction, id: Uuid) -> Result<Identities> {
	lock_identities(tx, [id]).await?;
	Identities::objects()
		.filter(Identities::field_id().eq(id))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or(Error::Unauthorized)
}

async fn end_sessions(
	tx: &mut AtomicTransaction,
	people: &[Uuid],
	sid: Option<&str>,
	now: DateTime<Utc>,
) -> Result<()> {
	if people.is_empty() {
		return Ok(());
	}
	let ids = OidcExchanges::objects()
		.filter(
			OidcExchanges::field_identity_id()
				.is_in(people.iter().copied().map(Some).collect::<Vec<_>>()),
		)
		.all_with_executor(tx)
		.await?
		.into_iter()
		.map(|row| row.id)
		.collect::<Vec<_>>();
	if !ids.is_empty() {
		lock_exchanges(tx, ids.iter().copied()).await?;
		for mut row in OidcExchanges::objects()
			.filter(OidcExchanges::field_id().is_in(ids))
			.all_with_executor(tx)
			.await?
		{
			if row.session_ended_at.is_none()
				&& sid.is_none_or(|id| row.provider_session.as_deref() == Some(id))
			{
				row.session_ended_at = Some(now);
				row.put(tx).await?;
			}
		}
	}
	let mcp_ids = McpClientSessions::objects()
		.filter(
			McpClientSessions::field_identity_id()
				.is_in(people.iter().copied().map(Some).collect::<Vec<_>>()),
		)
		.all_with_executor(tx)
		.await?
		.into_iter()
		.map(|row| row.id)
		.collect::<Vec<_>>();
	if !mcp_ids.is_empty() {
		lock_order::lock_rows::<lock_order::McpClientSessions, lock_order::Update>(
			tx,
			SortedIds::new(mcp_ids.iter().copied()),
		)
		.await?;
		for mut row in McpClientSessions::objects()
			.filter(McpClientSessions::field_id().is_in(mcp_ids))
			.all_with_executor(tx)
			.await?
		{
			if row.revoked_at.is_none()
				&& sid.is_none_or(|id| row.provider_session.as_deref() == Some(id))
			{
				row.revoked_at = Some(now);
				row.put(tx).await?;
				McpProtocolSessions::objects()
					.filter(McpProtocolSessions::field_client_session_id().eq(row.id))
					.delete_with_conn(tx)
					.await?;
			}
		}
	}
	Ok(())
}

pub(super) async fn logout_all(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
) -> Result<()> {
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let mut row = identity(tx, person.get()).await?;
			let now = Utc::now();
			row.valid_since = Some(now);
			row.updated_at = now;
			row.put(tx).await?;
			end_sessions(tx, &[person.get()], None, now).await
		})
		.await
}

#[async_trait]
impl Repository for Store {
	async fn reserve(&self, outside: &mut OutsideTx, pending: Pending) -> app::Result<()> {
		self.pool
			.atomic_with(outside, &Global, async |tx| {
				let now = pending.created_at;
				OidcExchanges::objects()
					.filter(OidcExchanges::field_session_token_hash().is_null())
					.filter(OidcExchanges::field_expires_at().lte(now))
					.delete_with_conn(tx)
					.await?;
				OidcExchanges::objects()
					.filter(OidcExchanges::field_session_expires_at().lte(now))
					.delete_with_conn(tx)
					.await?;
				pending_row(pending).add(tx).await
			})
			.await
			.map_err(Into::into)
	}

	async fn consume(
		&self,
		outside: &mut OutsideTx,
		binding: Binding,
		issuer: &str,
		callback_uri: &Url,
		now: DateTime<Utc>,
	) -> app::Result<Option<Pending>> {
		self.pool
			.atomic_with(outside, &Global, async |tx| {
				let Some(candidate) = OidcExchanges::objects()
					.filter(OidcExchanges::field_state_hash().eq(binding.state_hash.to_vec()))
					.all_with_executor(tx)
					.await?
					.pop()
				else {
					return Ok(None);
				};
				lock_exchanges(tx, [candidate.id]).await?;
				let Some(mut row) = OidcExchanges::objects()
					.filter(OidcExchanges::field_id().eq(candidate.id))
					.all_with_executor(tx)
					.await?
					.pop()
				else {
					return Ok(None);
				};
				if row.state_hash != binding.state_hash
					|| row.consumed_at.is_some()
					|| row.expires_at <= now
					|| row.created_at > now
					|| row.issuer != issuer
					|| row.callback_uri != callback_uri.as_str()
					|| row.browser_hash != binding.browser_hash
				{
					return Ok(None);
				}
				row.consumed_at = Some(now);
				let nonce = std::mem::take(&mut row.nonce).into();
				let pkce_verifier = std::mem::take(&mut row.pkce_verifier).into();
				row.put(tx).await?;
				Ok(Some(Pending {
					id: row.id,
					binding,
					issuer: row.issuer,
					nonce,
					pkce_verifier,
					callback_uri: callback_uri.clone(),
					return_to: row.return_to,
					created_at: row.created_at,
					expires_at: row.expires_at,
				}))
			})
			.await
			.map_err(Into::into)
	}

	async fn identify(
		&self,
		outside: &mut OutsideTx,
		verified: &SignIn,
		now: DateTime<Utc>,
	) -> app::Result<Account> {
		self.pool
			.atomic_with(outside, &Global, async |tx| {
				serialize(
					tx,
					LockResource::Identities,
					serde_json::to_string(&(&verified.issuer, &verified.subject))?,
				)
				.await?;
				let candidate = Identities::objects()
					.filter(Identities::field_issuer().eq(&verified.issuer))
					.filter(Identities::field_subject().eq(&verified.subject))
					.all_with_executor(tx)
					.await?
					.pop();
				let found = if let Some(existing) = candidate {
					lock_identities(tx, [existing.id]).await?;
					Identities::objects()
						.filter(Identities::field_id().eq(existing.id))
						.all_with_executor(tx)
						.await?
						.pop()
				} else {
					None
				};
				let new = found.is_none();
				let mut row = found.unwrap_or_else(|| Identities {
					id: Uuid::now_v7(),
					issuer: verified.issuer.clone(),
					subject: verified.subject.clone(),
					verified_email: None,
					display_name: None,
					valid_since: None,
					last_valid_at: None,
					disabled_at: None,
					created_at: now,
					updated_at: now,
				});
				row.verified_email = verified.verified_email.clone();
				row.display_name = verified.display_name.clone();
				row.updated_at = now;
				row.last_valid_at = Some(now);
				if new {
					row.add(tx).await?
				} else {
					row.put(tx).await?
				}
				Ok(account(&row))
			})
			.await
			.map_err(Into::into)
	}

	async fn open(&self, outside: &mut OutsideTx, session: Session) -> app::Result<()> {
		self.pool
			.atomic_with(outside, &Global, async |tx| {
				let person = identity(tx, session.identity_id.get()).await?;
				lock_exchanges(tx, [session.exchange_id]).await?;
				let mut row = OidcExchanges::objects()
					.filter(OidcExchanges::field_id().eq(session.exchange_id))
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or(Error::Unauthorized)?;
				if row.issuer != person.issuer
					|| row.consumed_at.is_none()
					|| row.session_token_hash.is_some()
					|| person.disabled_at.is_some()
					|| session_revoked(session.auth_time, person.valid_since)
				{
					return Err(Error::Unauthorized);
				}
				row.identity_id = Some(person.id);
				row.auth_time = Some(session.auth_time);
				row.provider_session = session.provider_session;
				row.session_token_hash = Some(session.session_token_hash.to_vec());
				row.csrf_hash = Some(session.csrf_hash.to_vec());
				row.session_expires_at = Some(session.session_expires_at);
				row.session_last_seen_at = session.session_last_seen_at;
				row.put(tx).await
			})
			.await
			.map_err(Into::into)
	}

	async fn session(
		&self,
		outside: &mut OutsideTx,
		token_hash: [u8; 32],
	) -> app::Result<Option<(Account, Session)>> {
		self.pool
			.atomic_with(outside, &Global, async |tx| {
				let Some(row) = OidcExchanges::objects()
					.filter(OidcExchanges::field_session_token_hash().eq(Some(token_hash.to_vec())))
					.all_with_executor(tx)
					.await?
					.pop()
				else {
					return Ok(None);
				};
				let Some(id) = row.identity_id else {
					return Ok(None);
				};
				let Some(person) = Identities::objects()
					.filter(Identities::field_id().eq(id))
					.all_with_executor(tx)
					.await?
					.pop()
				else {
					return Ok(None);
				};
				if row.issuer != person.issuer {
					return Ok(None);
				}
				Ok(Some((
					account(&person),
					Session {
						exchange_id: row.id,
						identity_id: id.into(),
						auth_time: row.auth_time.ok_or(Error::Unauthorized)?,
						provider_session: row.provider_session,
						session_token_hash: token_hash,
						csrf_hash: row
							.csrf_hash
							.and_then(|hash| hash.try_into().ok())
							.ok_or(Error::Unauthorized)?,
						session_expires_at: row.session_expires_at.ok_or(Error::Unauthorized)?,
						session_last_seen_at: row.session_last_seen_at,
						session_ended_at: row.session_ended_at,
					},
				)))
			})
			.await
			.map_err(Into::into)
	}

	async fn revoke(
		&self,
		outside: &mut OutsideTx,
		target: Revocation<'_>,
		now: DateTime<Utc>,
	) -> app::Result<()> {
		self.pool
			.atomic_with(outside, &Global, async |tx| {
				match target {
					Revocation::Browser {
						exchange_id,
						token_hash,
					} => {
						lock_exchanges(tx, [exchange_id]).await?;
						let mut row = OidcExchanges::objects()
							.filter(OidcExchanges::field_id().eq(exchange_id))
							.all_with_executor(tx)
							.await?
							.pop()
							.ok_or(Error::Unauthorized)?;
						if row.session_token_hash.as_deref() != Some(token_hash.as_slice()) {
							return Err(Error::Unauthorized);
						}
						row.session_ended_at.get_or_insert(now);
						row.put(tx).await
					}
					Revocation::Provider { issuer, claims } => {
						if claims.expires_at <= now
							|| claims.subject.is_none() && claims.session.is_none()
						{
							return Err(Error::Unauthorized);
						}
						let mut persons =
							Identities::objects().filter(Identities::field_issuer().eq(issuer));
						if let Some(sub) = &claims.subject {
							persons = persons.filter(Identities::field_subject().eq(sub));
						}
						let people_ids = persons
							.all_with_executor(tx)
							.await?
							.into_iter()
							.map(|p| p.id)
							.collect::<Vec<_>>();
						lock_identities(tx, people_ids.iter().copied()).await?;
						// A signed logout is itself a single-use exchange. Reserve its replay
						// identity in the same unique index and transaction as revocation.
						let binding = Binding {
							state_hash: Sha256::digest(serde_json::to_vec(&(
								"logout",
								issuer,
								&claims.jti,
							))?)
							.into(),
							browser_hash: [0; 32],
						};
						serialize(
							tx,
							LockResource::OidcExchanges,
							serde_json::to_string(&(issuer, &claims.jti))?,
						)
						.await?;
						if !OidcExchanges::objects()
							.filter(
								OidcExchanges::field_state_hash().eq(binding.state_hash.to_vec()),
							)
							.all_with_executor(tx)
							.await?
							.is_empty()
						{
							return Err(Error::Unauthorized);
						}
						let mut replay = pending_row(Pending {
							id: Uuid::now_v7(),
							binding,
							issuer: issuer.into(),
							nonce: String::new().into(),
							pkce_verifier: String::new().into(),
							callback_uri: Url::parse("urn:aidash:provider-logout")
								.expect("literal URN"),
							return_to: String::new(),
							created_at: now,
							expires_at: claims.expires_at,
						});
						replay.consumed_at = Some(now);
						replay.add(tx).await?;
						end_sessions(tx, &people_ids, claims.session.as_deref(), now).await?;
						Ok(())
					}
				}
			})
			.await
			.map_err(Into::into)
	}
}
