//! A one-time identity handoff, like the native dashboard exchange. A distinct
//! issuer and callback keep these rows out of sign-in. The row never has a
//! dashboard session token. It carries opaque ids, never Pod or object keys.
use super::*;
use aidash_domain::identity::dashboard::session_revoked;
use chrono::Duration;
use sha2::{Digest, Sha256};
const HANDOFF: &str = "urn:aidash:preview:v1";

#[derive(Serialize, Deserialize)]
pub(super) struct Binding {
	pub ws: WorkspaceId,
	pub person: IdentityId,
	pub pin: Pin,
	label: PreviewLabel,
	credential: Uuid,
	idle_seconds: i64,
	bytes: u64,
}
fn digest(value: &str) -> Vec<u8> {
	Sha256::digest(value.as_bytes()).to_vec()
}

pub(super) struct Grant {
	pub binding: Binding,
	pub row: OidcExchanges,
	person: Identities,
	session: OidcExchanges,
}

fn verify_credential(
	id: &Identities,
	row: &OidcExchanges,
	person: IdentityId,
	hash: &[u8],
	now: DateTime<Utc>,
) -> Result<()> {
	if id.disabled_at.is_some()
		|| row.issuer != id.issuer
		|| row.identity_id != Some(person.get())
		|| row.session_token_hash.as_deref() != Some(hash)
		|| row.session_ended_at.is_some()
		|| row.session_expires_at.is_none_or(|expires| expires <= now)
		|| row
			.auth_time
			.is_none_or(|at| session_revoked(at, id.valid_since))
		|| (row.callback_uri == "urn:aidash:desktop:session" && row.expires_at <= now)
	{
		return Err(denied());
	}
	Ok(())
}

async fn credential(
	tx: &mut Tx,
	person: IdentityId,
	hash: &[u8],
) -> Result<(Identities, OidcExchanges)> {
	use crate::database::lock_order::{self, SortedIds};
	lock_order::lock_rows::<lock_order::Identities, lock_order::Update>(
		tx,
		SortedIds::new([person.get()]),
	)
	.await?;
	let id = Identities::objects()
		.filter(Identities::field_id().eq(person.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(denied)?;
	let candidate = OidcExchanges::objects()
		.filter(OidcExchanges::field_session_token_hash().eq(Some(hash.to_vec())))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(denied)?;
	lock_order::lock_rows::<lock_order::OidcExchanges, lock_order::Update>(
		tx,
		SortedIds::new([candidate.id]),
	)
	.await?;
	let row = OidcExchanges::objects()
		.filter(OidcExchanges::field_id().eq(candidate.id))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(denied)?;
	Ok((id, row))
}

fn idle_limit(native: bool) -> Result<i64> {
	let (key, default) = if native {
		("AIDASH_DESKTOP_IDLE_SECONDS", 2592000)
	} else {
		("AIDASH_OIDC_SESSION_IDLE_SECONDS", 1800)
	};
	env::var(key)
		.unwrap_or_else(|_| default.to_string())
		.parse()
		.ok()
		.filter(|s| *s > 0)
		.ok_or_else(|| Error::Invalid(format!("Invalid {key}")))
}

impl Gateway {
	pub(super) async fn issue(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		token: &str,
		ws: WorkspaceId,
		pin: Pin,
	) -> Result<api::Issued> {
		let hash = digest(token);
		self.store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let (identity, session) = credential(tx, person, &hash).await?;
				let now = crate::lock_workspace(tx, ws).await?;
				verify_credential(&identity, &session, person, &hash, now)?;
				let native = session.callback_uri == "urn:aidash:desktop:session";
				let origin = if native {
					preview::origin(&session.return_to)?
				} else {
					let url = reqwest::Url::parse(&session.callback_uri).map_err(|_| denied())?;
					preview::origin(&url.origin().ascii_serialization())?
				};
				preview::refuse_shared_registrable_domain(&self.domain, &origin)?;
				let (state, _) = Box::pin(crate::store::load(tx, ws)).await?;
				pin.admit(&state, person, now).await?;
				let secret = PreviewSecret::generate()?;
				let expires_at = now + Duration::seconds(preview::TICKET_SECONDS);
				let binding = Binding {
					ws,
					person,
					pin,
					credential: session.id,
					label: PreviewLabel::generate()?,
					idle_seconds: idle_limit(native)?,
					bytes: 0,
				};
				let url =
					api::ticket_url(&binding.label.host(&self.domain), self.port, &secret, None);
				OidcExchanges::objects()
					.filter(OidcExchanges::field_callback_uri().eq(HANDOFF.to_owned()))
					.filter(OidcExchanges::field_expires_at().lte(now))
					.delete_with_conn(tx)
					.await?;
				OidcExchanges {
					id: Uuid::new_v4(),
					state_hash: digest(secret.expose()),
					browser_hash: hash,
					issuer: HANDOFF.into(),
					callback_uri: HANDOFF.into(),
					nonce: serde_json::to_string(&binding)?,
					return_to: origin,
					pkce_verifier: String::new(),
					created_at: now,
					expires_at,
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
				.add(tx)
				.await?;
				Ok(api::Issued { url, expires_at })
			})
			.await
	}

	// This first lookup only routes to the correct forced-RLS scope. Re-read
	// both the handoff and its issuer under locks inside that transaction.
	pub(super) async fn workspace(
		&self,
		outside: &mut OutsideTx,
		secret: &str,
	) -> Result<WorkspaceId> {
		PreviewSecret::parse(secret).map_err(|_| denied())?;
		self.store
			.pool
			.atomic_with(outside, &DatabaseScope::Global, async |tx| {
				let row = OidcExchanges::objects()
					.filter(OidcExchanges::field_state_hash().eq(digest(secret)))
					.filter(OidcExchanges::field_callback_uri().eq(HANDOFF.to_owned()))
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or_else(denied)?;
				Ok(serde_json::from_str::<Binding>(&row.nonce)?.ws)
			})
			.await
	}

	pub(super) async fn grant(
		&self,
		tx: &mut Tx,
		ws: WorkspaceId,
		host: &str,
		secret: &str,
	) -> Result<Grant> {
		use crate::database::lock_order::{self, SortedIds};
		let secret_hash = digest(secret);
		let candidate = OidcExchanges::objects()
			.filter(OidcExchanges::field_state_hash().eq(secret_hash.clone()))
			.filter(OidcExchanges::field_callback_uri().eq(HANDOFF.to_owned()))
			.all_with_executor(tx)
			.await?
			.pop()
			.ok_or_else(denied)?;
		let initial_binding: Binding = serde_json::from_str(&candidate.nonce)?;
		lock_order::lock_rows::<lock_order::Identities, lock_order::Update>(
			tx,
			SortedIds::new([initial_binding.person.get()]),
		)
		.await?;
		lock_order::lock_rows::<lock_order::OidcExchanges, lock_order::Update>(
			tx,
			SortedIds::new([candidate.id, initial_binding.credential]),
		)
		.await?;
		let person = Identities::objects()
			.filter(Identities::field_id().eq(initial_binding.person.get()))
			.all_with_executor(tx)
			.await?
			.pop()
			.ok_or_else(denied)?;
		let row = OidcExchanges::objects()
			.filter(OidcExchanges::field_id().eq(candidate.id))
			.all_with_executor(tx)
			.await?
			.pop()
			.ok_or_else(denied)?;
		if row.state_hash != secret_hash || row.callback_uri != HANDOFF {
			return Err(denied());
		}
		let binding: Binding = serde_json::from_str(&row.nonce)?;
		if binding.person != initial_binding.person
			|| binding.credential != initial_binding.credential
		{
			return Err(denied());
		}
		let expected = binding.label.host(&self.domain);
		if binding.ws != ws
			|| row.issuer != HANDOFF
			|| !(host == format!("{expected}:{}", self.port.unwrap_or(443))
				|| self.port.is_none() && host == expected)
		{
			return Err(denied());
		}
		let session = OidcExchanges::objects()
			.filter(OidcExchanges::field_id().eq(binding.credential))
			.all_with_executor(tx)
			.await?
			.pop()
			.ok_or_else(denied)?;
		Ok(Grant {
			binding,
			row,
			person,
			session,
		})
	}
}

impl Grant {
	pub(super) fn verify_active(&self, now: DateTime<Utc>) -> Result<()> {
		if self.row.expires_at <= now {
			return Err(expired());
		}
		verify_credential(
			&self.person,
			&self.session,
			self.binding.person,
			&self.row.browser_hash,
			now,
		)?;
		if self.session.id != self.binding.credential
			|| self
				.session
				.session_last_seen_at
				.is_none_or(|seen| (now - seen).num_seconds() >= self.binding.idle_seconds)
		{
			return Err(denied());
		}
		Ok(())
	}
	fn viewer(&self) -> preview::Viewer {
		preview::Viewer {
			workspace_id: self.binding.ws,
			identity_id: self.binding.person,
		}
	}
	fn preview(&self) -> api::Preview {
		api::Preview {
			id: self.row.id,
			label: self.binding.label.clone(),
			kind: self.binding.pin.target(self.binding.ws),
		}
	}
	pub(super) fn viewing(
		&self,
		state: &WorkspaceState,
		now: DateTime<Utc>,
	) -> Result<api::ViewingSession> {
		if self.row.consumed_at.is_none() {
			return Err(denied());
		}
		let session = preview::Session {
			viewer: self.viewer(),
			expires_at: self.row.expires_at,
		};
		session.accept(now, state.access(self.binding.person)?)?;
		Ok(api::ViewingSession {
			id: self.row.id,
			session,
			preview: self.preview(),
			credential_id: self.binding.credential,
			frame_ancestor: self.row.return_to.clone(),
		})
	}
	pub(super) async fn exchange(
		mut self,
		tx: &mut Tx,
		state: &WorkspaceState,
		ticket: &str,
		now: DateTime<Utc>,
	) -> Result<api::Exchange> {
		if self.row.consumed_at.is_some() {
			return Err(denied());
		}
		self.binding
			.pin
			.admit(state, self.binding.person, now)
			.await?;
		let mut issued = api::TicketIssue {
			preview_id: self.row.id,
			credential_id: self.binding.credential,
			digest: self.row.state_hash.iter().fold(String::new(), |mut s, b| {
				use std::fmt::Write;
				let _ = write!(s, "{b:02x}");
				s
			}),
			ticket: preview::Ticket {
				viewer: self.viewer(),
				expires_at: self.row.expires_at,
				used_at: self.row.consumed_at,
				origin: self.row.return_to.clone(),
			},
		};
		let session = issued.exchange(
			self.preview(),
			&PreviewSecret::parse(ticket)?,
			state.access(self.binding.person)?,
			self.binding.credential,
			&self.row.return_to,
			now,
		)?;
		let cookie = PreviewSecret::generate()?;
		self.row.state_hash = digest(cookie.expose());
		self.row.consumed_at = issued.ticket.used_at;
		self.row.expires_at = session.session.expires_at;
		self.row.put(tx).await?;
		Ok(api::Exchange {
			cookie,
			max_age: preview::SESSION_SECONDS,
		})
	}
	pub(super) async fn account(tx: &mut Tx, ws: WorkspaceId, id: Uuid, bytes: u64) -> Result<()> {
		use crate::database::lock_order::{self, SortedIds};
		lock_order::lock_rows::<lock_order::OidcExchanges, lock_order::Update>(
			tx,
			SortedIds::new([id]),
		)
		.await?;
		let mut row = OidcExchanges::objects()
			.filter(OidcExchanges::field_id().eq(id))
			.filter(OidcExchanges::field_callback_uri().eq(HANDOFF.to_owned()))
			.all_with_executor(tx)
			.await?
			.pop()
			.ok_or_else(denied)?;
		let mut binding: Binding = serde_json::from_str(&row.nonce)?;
		if binding.ws != ws || row.consumed_at.is_none() {
			return Err(denied());
		}
		binding.bytes = binding.bytes.saturating_add(bytes);
		row.nonce = serde_json::to_string(&binding)?;
		row.put(tx).await
	}
}
