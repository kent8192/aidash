//! Protocol 2. Use the global exchange store for single-use handoffs and
//! native sessions. A separate, non-login exchange per refresh hash records
//! exactly which successor was prepared. It never stores a usable token.
use super::*;
use crate::models::OidcExchanges as Exchange;
use aidash_domain::identity::{
	dashboard::session_revoked,
	desktop::{ACCESS_PREFIX, REFRESH_PREFIX, Rotation, Session, rotation, valid_secret},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

const NATIVE: &str = "urn:aidash:desktop:session";
const TOKEN: &str = "urn:aidash:desktop:refresh";

fn token(prefix: &str) -> Result<SecretString> {
	let mut bytes = [0u8; 32];
	getrandom::fill(&mut bytes)
		.map_err(|_| Error::Internal("Desktop credential generation failed".into()))?;
	Ok(format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes)).into())
}
fn seconds(name: &str, default: i64, max: i64) -> Result<i64> {
	let n = duration(name, default)?.num_seconds();
	if !(60..=max).contains(&n) {
		return Err(Error::Invalid(format!("Invalid {name}")));
	}
	Ok(n)
}
fn native(row: &Exchange, now: DateTime<Utc>, access: bool) -> Result<bool> {
	Ok(Session {
		desktop: row.callback_uri == NATIVE,
		revoked_at: row.session_ended_at,
		expires_at: row.session_expires_at.ok_or(Error::Unauthorized)?,
		last_activity_at: row.session_last_seen_at.ok_or(Error::Unauthorized)?,
		idle_seconds: Some(seconds("AIDASH_DESKTOP_IDLE_SECONDS", 2592000, 31536000)?),
		access_expires_at: Some(row.expires_at),
	}
	.current(now, access))
}
pub(super) fn live(
	config: &Oidc,
	row: &Exchange,
	now: DateTime<Utc>,
	bearer: bool,
) -> Result<bool> {
	if bearer {
		return Ok(row.return_to == origin(config) && native(row, now, true)?);
	}
	Ok(row.callback_uri == config.callback.as_str()
		&& row
			.session_last_seen_at
			.is_some_and(|seen| now - seen < config.idle))
}
fn origin(c: &Oidc) -> String {
	c.callback.origin().ascii_serialization()
}
fn callback(uri: &str) -> Result<Url> {
	let invalid = || {
		Error::Invalid("Desktop callback requires an explicit loopback port and /callback".into())
	};
	let url = Url::parse(uri).map_err(|_| invalid())?;
	let port = url.port().filter(|p| *p > 0).ok_or_else(invalid)?;
	if uri != format!("http://127.0.0.1:{port}/callback") {
		return Err(invalid());
	}
	Ok(url)
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
	redirect_uri: String,
	state: String,
	code_challenge: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proof {
	code: SecretString,
	state: String,
	verifier: SecretString,
	redirect_uri: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Renewal {
	refresh_token: SecretString,
	next_token: Option<SecretString>,
}

fn blank(c: &Oidc, uri: String, state: [u8; 32], expires_at: DateTime<Utc>) -> Exchange {
	Exchange {
		id: Uuid::new_v4(),
		state_hash: state.to_vec(),
		browser_hash: vec![0; 32],
		issuer: c.provider.issuer.clone(),
		nonce: String::new(),
		pkce_verifier: String::new(),
		callback_uri: uri,
		return_to: origin(c),
		created_at: Utc::now(),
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
}
async fn start(store: &Store, outside: &mut OutsideTx, c: &Oidc, input: Start) -> Result<Reply> {
	callback(&input.redirect_uri)?;
	if !valid_secret(&input.state)
		|| input.code_challenge.len() != 43
		|| URL_SAFE_NO_PAD.decode(&input.code_challenge).is_err()
	{
		return Err(Error::Invalid(
			"Invalid desktop state or S256 challenge".into(),
		));
	}
	let mut row = blank(
		c,
		input.redirect_uri,
		token_hash(&token("")?),
		Utc::now() + Duration::minutes(5),
	);
	row.nonce = input.state;
	row.pkce_verifier = input.code_challenge;
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			exchanges::serialize(
				tx,
				crate::database::lock_order::LockResource::OidcExchanges,
				"desktop-handoffs/v2".into(),
			)
			.await?;
			Exchange::objects()
				.filter(Exchange::field_session_token_hash().is_null())
				.filter(Exchange::field_expires_at().lte(Utc::now()))
				.delete_with_conn(tx)
				.await?;
			if Exchange::objects()
				.filter(Exchange::field_consumed_at().is_null())
				.count_with_db(tx)
				.await? >= 10000
			{
				return Err(Error::Unavailable("Too many pending sign-ins".into()));
			}
			row.add(tx).await
		})
		.await?;
	Reply::json(
		json!({"authorization_url":format!("{}/auth/desktop/authorize?request={}",origin(c),row.id)}),
	)
}

fn verify_browser(
	person: &Identities,
	active: &Exchange,
	c: &Oidc,
	binding: &[u8],
	now: DateTime<Utc>,
) -> Result<()> {
	if person.disabled_at.is_some()
		|| person.issuer != c.provider.issuer
		|| active.issuer != c.provider.issuer
		|| active.identity_id != Some(person.id)
		|| active.session_token_hash.as_deref() != Some(binding)
		|| active.session_ended_at.is_some()
		|| active.session_expires_at.is_none_or(|at| at <= now)
		|| active
			.auth_time
			.is_none_or(|at| session_revoked(at, person.valid_since))
		|| !live(c, active, now, false)?
	{
		return Err(Error::Unauthorized);
	}
	Ok(())
}

async fn lock_person_and_exchanges(
	tx: &mut AtomicTransaction,
	person_id: Uuid,
	exchange_ids: impl IntoIterator<Item = Uuid>,
) -> Result<Identities> {
	use crate::database::lock_order::{self, SortedIds};
	lock_order::lock_rows::<lock_order::Identities, lock_order::Update>(
		tx,
		SortedIds::new([person_id]),
	)
	.await?;
	lock_order::lock_rows::<lock_order::OidcExchanges, lock_order::Update>(
		tx,
		SortedIds::new(exchange_ids),
	)
	.await?;
	Identities::objects()
		.filter(Identities::field_id().eq(person_id))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or(Error::Unauthorized)
}

fn consent_page(id: Uuid, csrf: &SecretString, uri: &Url) -> Result<Reply> {
	let csrf = csrf.expose_secret();
	if !valid_secret(csrf) {
		return Err(Error::Unauthorized);
	}
	let mut reply = Reply::empty(StatusCode::OK);
	reply.headers.insert(
		"content-type",
		HeaderValue::from_static("text/html; charset=utf-8"),
	);
	let csp = format!(
		"default-src 'none'; form-action 'self' {}; frame-ancestors 'none'; base-uri 'none'",
		uri.origin().ascii_serialization()
	);
	reply.headers.insert(
		"content-security-policy",
		HeaderValue::from_str(&csp).map_err(|_| Error::Unauthorized)?,
	);
	reply.body=format!(r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="referrer" content="same-origin"><title>Aidash Desktop</title>
<h1>Sign in to Aidash Desktop</h1><p>Allow the app on this computer to use your current Aidash account?</p>
<form action="/auth/desktop/authorize" method="post"><input type="hidden" name="request" value="{id}"><input type="hidden" name="csrf" value="{csrf}"><button type="submit">Continue to Aidash Desktop</button></form><p>Close this page to cancel.</p></html>"#).into();
	Ok(reply)
}

async fn authorize(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	c: &Oidc,
) -> Result<Reply> {
	let post = req.method == "POST";
	let form = if post {
		c.origin(req).map_err(|_| connections::denied())?;
		let body = std::str::from_utf8(&req.body).map_err(|_| Error::Unauthorized)?;
		Url::parse(&format!("http://localhost/?{body}"))
			.map_err(|_| Error::Unauthorized)?
			.query_pairs()
			.into_owned()
			.collect()
	} else {
		req.query.clone()
	};
	let id: Uuid = form
		.get("request")
		.and_then(|v| v.parse().ok())
		.ok_or(Error::Unauthorized)?;
	let result = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let initial = Exchange::objects()
				.filter(Exchange::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			if initial.return_to != origin(c)
				|| initial.issuer != c.provider.issuer
				|| initial.expires_at <= Utc::now()
				|| initial.consumed_at.is_some()
			{
				return Err(Error::Unauthorized);
			}
			let mut uri = callback(&initial.callback_uri)?;
			let Ok(session) = cookie(req, "aidash-session") else {
				if !post && initial.browser_hash == [0; 32] {
					return Ok(None);
				}
				return Err(Error::Unauthorized);
			};
			let binding = token_hash(&session);
			let candidate = Exchange::objects()
				.filter(Exchange::field_session_token_hash().eq(binding.to_vec()))
				.all_with_executor(tx)
				.await?
				.pop();
			let Some((active_id, person_id)) =
				candidate.and_then(|r| r.identity_id.map(|p| (r.id, p)))
			else {
				if !post && initial.browser_hash == [0; 32] {
					return Ok(None);
				}
				return Err(Error::Unauthorized);
			};
			let person = lock_person_and_exchanges(tx, person_id, [id, active_id]).await?;
			let mut row = Exchange::objects()
				.filter(Exchange::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let now = Utc::now();
			if row.return_to != origin(c)
				|| row.issuer != c.provider.issuer
				|| row.expires_at <= now
				|| row.consumed_at.is_some()
			{
				return Err(Error::Unauthorized);
			}
			let active = Exchange::objects()
				.filter(Exchange::field_id().eq(active_id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			if let Err(err) = verify_browser(&person, &active, c, &binding, now) {
				if matches!(err, Error::Unauthorized) && !post && row.browser_hash == [0; 32] {
					return Ok(None);
				}
				return Err(err);
			}
			let csrf = if post {
				SecretString::from(form.get("csrf").ok_or(Error::Unauthorized)?.as_str())
			} else {
				cookie(req, "aidash-csrf")?
			};
			if active.csrf_hash.as_deref() != Some(token_hash(&csrf).as_slice()) {
				return Err(connections::denied());
			}
			if !post {
				if row.browser_hash != [0; 32] && row.browser_hash != binding {
					return Err(Error::Unauthorized);
				}
				row.browser_hash = binding.to_vec();
				row.put(tx).await?;
				return Ok(Some(consent_page(id, &csrf, &uri)?));
			}
			if row.browser_hash != binding {
				return Err(Error::Unauthorized);
			}
			let code = token("")?;
			let now = Utc::now();
			row.state_hash = token_hash(&code).to_vec();
			row.consumed_at = Some(now);
			row.expires_at = now + Duration::seconds(60);
			row.put(tx).await?;
			uri.query_pairs_mut()
				.append_pair("code", code.expose_secret())
				.append_pair("state", &row.nonce);
			Ok(Some(redirect(uri.as_str())?))
		})
		.await?;
	match result {
		Some(reply) => Ok(reply),
		None => {
			begin_login(
				store,
				outside,
				&format!("/auth/desktop/authorize?request={id}"),
				true,
			)
			.await
		}
	}
}

async fn issue(
	tx: &mut AtomicTransaction,
	c: &Oidc,
	session: &mut Exchange,
	refresh: &SecretString,
	new: bool,
) -> Result<Reply> {
	let now = Utc::now();
	let lifetime = seconds("AIDASH_DESKTOP_ACCESS_SECONDS", 300, 900)?;
	let deadline = session.session_expires_at.ok_or(Error::Unauthorized)?;
	let end = (now + Duration::seconds(lifetime)).min(deadline);
	let expires_in = (end - now).num_seconds();
	if expires_in <= 0 {
		return Err(Error::Unauthorized);
	}
	let access = token(ACCESS_PREFIX)?;
	let hash = token_hash(refresh);
	session.browser_hash = hash.to_vec();
	session.session_token_hash = Some(token_hash(&access).to_vec());
	session.expires_at = end;
	session.put(tx).await?;
	if new {
		let mut record = blank(c, TOKEN.into(), hash, deadline);
		record.nonce = session.id.to_string();
		// Identifies a refresh entry, never a login that can be completed.
		record.consumed_at = Some(now);
		record.add(tx).await?;
	}
	Reply::json(json!({
		"access_token":access.expose_secret(),
		"refresh_token":refresh.expose_secret(),
		"expires_in":expires_in,
	}))
}

async fn exchange(store: &Store, outside: &mut OutsideTx, c: &Oidc, proof: Proof) -> Result<Reply> {
	if !valid_secret(proof.code.expose_secret()) || !valid_secret(proof.verifier.expose_secret()) {
		return Err(Error::Unauthorized);
	}
	let code_hash = token_hash(&proof.code);
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let initial = Exchange::objects()
				.filter(Exchange::field_state_hash().eq(code_hash.to_vec()))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let parent_initial = Exchange::objects()
				.filter(Exchange::field_session_token_hash().eq(initial.browser_hash.clone()))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let person_id = parent_initial.identity_id.ok_or(Error::Unauthorized)?;
			let person =
				lock_person_and_exchanges(tx, person_id, [initial.id, parent_initial.id]).await?;
			let mut row = Exchange::objects()
				.filter(Exchange::field_id().eq(initial.id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let now = Utc::now();
			if row.state_hash != code_hash
				|| row.return_to != origin(c)
				|| row.issuer != c.provider.issuer
				|| row.expires_at <= now
				|| row.session_token_hash.is_some()
				|| row.consumed_at.is_none()
				|| row.callback_uri != proof.redirect_uri
				|| callback(&proof.redirect_uri).is_err()
				|| row.nonce != proof.state
				|| row.pkce_verifier != app::provider_authorization::challenge(&proof.verifier)
			{
				return Err(Error::Unauthorized);
			}
			let parent = Exchange::objects()
				.filter(Exchange::field_id().eq(parent_initial.id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			verify_browser(&person, &parent, c, &row.browser_hash, now)?;
			row.identity_id = parent.identity_id;
			row.auth_time = parent.auth_time;
			row.provider_session = parent.provider_session;
			row.session_last_seen_at = Some(now);
			row.callback_uri = NATIVE.into();
			row.nonce.clear();
			row.pkce_verifier.clear();
			row.csrf_hash = Some(vec![0; 32]);
			row.session_expires_at = Some(
				now + Duration::seconds(seconds(
					"AIDASH_DESKTOP_ABSOLUTE_SECONDS",
					7776000,
					31536000,
				)?),
			);
			issue(tx, c, &mut row, &token(REFRESH_PREFIX)?, true).await
		})
		.await
}

async fn renew(
	store: &Store,
	outside: &mut OutsideTx,
	c: &Oidc,
	input: Renewal,
	revoke: bool,
) -> Result<Reply> {
	let valid = |secret: &SecretString| {
		secret.expose_secret().starts_with(REFRESH_PREFIX) && valid_secret(secret.expose_secret())
	};
	if !valid(&input.refresh_token)
		|| input.next_token.is_none() != revoke
		|| input
			.next_token
			.as_ref()
			.is_some_and(|n| !valid(n) || n.expose_secret() == input.refresh_token.expose_secret())
	{
		return Err(Error::Unauthorized);
	}
	let hash = token_hash(&input.refresh_token);
	let result = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let record_initial = Exchange::objects()
				.filter(Exchange::field_state_hash().eq(hash.to_vec()))
				.filter(Exchange::field_callback_uri().eq(TOKEN))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let id = Uuid::parse_str(&record_initial.nonce).map_err(|_| Error::Unauthorized)?;
			let session_initial = Exchange::objects()
				.filter(Exchange::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let person_id = session_initial.identity_id.ok_or(Error::Unauthorized)?;
			let person = lock_person_and_exchanges(tx, person_id, [record_initial.id, id]).await?;
			let mut record = Exchange::objects()
				.filter(Exchange::field_id().eq(record_initial.id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			if record.state_hash != hash || record.callback_uri != TOKEN {
				return Err(Error::Unauthorized);
			}
			let mut session = Exchange::objects()
				.filter(Exchange::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let now = Utc::now();
			if session.return_to != origin(c)
				|| session.issuer != c.provider.issuer
				|| person.issuer != session.issuer
				|| person.disabled_at.is_some()
				|| session
					.auth_time
					.is_none_or(|at| session_revoked(at, person.valid_since))
				|| !native(&session, now, false)?
			{
				return Err(Error::Unauthorized);
			}
			let Some(next) = input.next_token else {
				session.session_ended_at = Some(now);
				session.put(tx).await?;
				return Ok(Some(Reply::empty(StatusCode::NO_CONTENT)));
			};
			let successor = token_hash(&next);
			let previous =
				(record.browser_hash != [0; 32]).then_some(record.browser_hash.as_slice());
			let decision = rotation(previous, &successor, session.browser_hash == successor);
			let new = decision == Rotation::Issue;
			if decision == Rotation::Revoke || new && session.browser_hash != hash {
				// Commit revocation before surfacing the replay failure.
				session.session_ended_at = Some(now);
				session.put(tx).await?;
				return Ok(None);
			}
			if new {
				record.browser_hash = successor.to_vec();
				record.put(tx).await?;
			}
			Ok(Some(issue(tx, c, &mut session, &next, new).await?))
		})
		.await?;
	result.ok_or(Error::Unauthorized)
}

pub(super) async fn handle(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	c: &Oidc,
) -> Result<Reply> {
	match (req.method.as_str(), req.path.as_str()) {
		("POST", "/auth/desktop/start") => {
			start(store, outside, c, serde_json::from_slice(&req.body)?).await
		}
		("GET" | "POST", "/auth/desktop/authorize") => {
			Box::pin(authorize(store, outside, req, c)).await
		}
		("POST", "/auth/desktop/exchange") => {
			exchange(
				store,
				outside,
				c,
				serde_json::from_slice(&req.body).map_err(|_| Error::Unauthorized)?,
			)
			.await
		}
		("POST", "/auth/desktop/refresh" | "/auth/desktop/revoke") => {
			renew(
				store,
				outside,
				c,
				serde_json::from_slice(&req.body).map_err(|_| Error::Unauthorized)?,
				req.path.ends_with("/revoke"),
			)
			.await
		}
		_ => Err(Error::NotFound("Desktop endpoint".into())),
	}
}
