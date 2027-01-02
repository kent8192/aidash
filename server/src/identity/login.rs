use super::*;
mod desktop;
use crate::models::{Identities, OidcExchanges};
use aidash_domain::{
	Tenant,
	external_agent::{ExternalAgentAuthMode, Harness},
	identity::Principal,
};
use aidash_integrations::oidc;
use app::{
	sign_in::{Callback, Service},
	tenants::token_hash,
};
use http::header::{CACHE_CONTROL, LOCATION, SET_COOKIE};

pub(super) struct Oidc {
	pub provider: oidc::Settings,
	pub callback: Url,
	pub lifetime: Duration,
	pub idle: Duration,
}

fn setting(name: &str) -> Result<String> {
	env::var(name)
		.ok()
		.filter(|s| !s.trim().is_empty())
		.ok_or_else(|| Error::Invalid(format!("Missing {name}")))
}

fn duration(name: &str, default: i64) -> Result<Duration> {
	let seconds = env::var(name)
		.unwrap_or_else(|_| default.to_string())
		.parse::<i64>()
		.ok();
	seconds
		.filter(|n| *n > 0)
		.and_then(Duration::try_seconds)
		.ok_or_else(|| Error::Invalid(format!("Invalid {name}")))
}

pub(super) fn from_env() -> Result<Option<Oidc>> {
	if env::var_os("AIDASH_OIDC_CLIENT_ID").is_none() {
		return Ok(None);
	}
	let issuer =
		env::var("AIDASH_OIDC_ISSUER").unwrap_or_else(|_| "https://accounts.google.com".into());
	let origin = setting("AIDASH_OIDC_PUBLIC_ORIGIN")?;
	let invalid = || Error::Invalid("OIDC requires a trusted HTTPS origin or HTTP loopback".into());
	let callback = Url::parse(&format!(
		"{}/auth/oidc/callback",
		origin.trim_end_matches('/')
	))
	.map_err(|_| invalid())?;
	if callback.origin().ascii_serialization() != origin.trim_end_matches('/') {
		return Err(invalid());
	}
	for address in [&callback, &Url::parse(&issuer).map_err(|_| invalid())?] {
		if address.scheme() != "https"
			&& !(address.scheme() == "http"
				&& matches!(
					address.host_str(),
					Some("127.0.0.1" | "localhost" | "[::1]")
				)) {
			return Err(invalid());
		}
	}
	Ok(Some(Oidc {
		provider: oidc::Settings {
			issuer,
			client_id: setting("AIDASH_OIDC_CLIENT_ID")?,
			client_secret: setting("AIDASH_OIDC_CLIENT_SECRET")?,
		},
		callback,
		lifetime: duration("AIDASH_OIDC_SESSION_ABSOLUTE_SECONDS", 43200)?,
		idle: duration("AIDASH_OIDC_SESSION_IDLE_SECONDS", 1800)?,
	}))
}

impl Oidc {
	fn service<'a>(&'a self, store: &'a Store) -> Result<Service<'a>> {
		let verifier: &dyn app::sign_in::Verifier = if crate::bootstrap::build::current()
			.extension
			.owns_issuer(&self.provider.issuer)
		{
			store
				.sign_in
				.as_deref()
				.ok_or_else(|| Error::Unavailable("No verifier for this issuer".into()))?
		} else {
			&self.provider
		};
		Ok(Service {
			repository: store,
			directory: store,
			verifier,
			issuer: &self.provider.issuer,
			callback_uri: &self.callback,
			session_lifetime: self.lifetime,
		})
	}
	fn origin(&self, req: &Request) -> Result<String> {
		let origin = self.callback.origin().ascii_serialization();
		if req.header("origin") != Some(origin.as_str()) {
			return Err(Error::Unauthorized);
		}
		Ok(origin)
	}
	fn set(&self, r: &mut Reply, name: &str, value: &str, age: i64) -> Result<()> {
		let secure = if self.callback.scheme() == "https" {
			"; Secure"
		} else {
			""
		};
		let private = if name == "aidash-csrf" {
			""
		} else {
			"; HttpOnly"
		};
		let cookie =
			format!("{name}={value}; Path=/; Max-Age={age}; SameSite=Lax{private}{secure}");
		r.headers.append(
			SET_COOKIE,
			HeaderValue::from_str(&cookie)
				.map_err(|_| Error::Internal("Invalid login cookie".into()))?,
		);
		Ok(())
	}
}

pub(super) fn cookie(req: &Request, name: &str) -> Result<SecretString> {
	req.header("cookie")
		.unwrap_or_default()
		.split(';')
		.filter_map(|c| c.trim().split_once('='))
		.find(|&(key, value)| key == name && !value.is_empty())
		.map(|(_, v)| v.to_owned().into())
		.ok_or(Error::Unauthorized)
}

fn settings(store: &Store) -> Result<&Oidc> {
	store
		.identity
		.login
		.as_deref()
		.ok_or_else(|| Error::Unavailable("OIDC is not configured".into()))
}

async fn profile(store: &Store, outside: &mut OutsideTx, req: &Request) -> Result<Identities> {
	let config = settings(store)?;
	let bearer = req
		.header("authorization")
		.and_then(|s| s.strip_prefix("Bearer "));
	let token = match bearer {
		Some(value) if value.starts_with(aidash_domain::identity::desktop::ACCESS_PREFIX) => {
			SecretString::from(value.to_owned())
		}
		Some(_) => return Err(Error::Unauthorized),
		None => cookie(req, "aidash-session")?,
	};
	let csrf = if bearer.is_none() && !matches!(req.method.as_str(), "GET" | "HEAD" | "OPTIONS") {
		config.origin(req)?;
		Some(token_hash(&SecretString::from(
			req.header("x-aidash-csrf")
				.ok_or(Error::Unauthorized)?
				.to_owned(),
		)))
	} else {
		None
	};
	let now = Utc::now();
	let Principal::Person(id) = config.service(store)?.session(outside, &token, now).await? else {
		return Err(Error::Unauthorized);
	};
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			use crate::database::lock_order::{self, SortedIds};
			lock_order::lock_rows::<lock_order::Identities, lock_order::Update>(
				tx,
				SortedIds::new([id.get()]),
			)
			.await?;
			let person = Identities::objects()
				.filter(Identities::field_id().eq(id.get()))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let hash = token_hash(&token);
			let candidate = OidcExchanges::objects()
				.filter(OidcExchanges::field_session_token_hash().eq(Some(hash.to_vec())))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			lock_order::lock_rows::<lock_order::OidcExchanges, lock_order::Update>(
				tx,
				SortedIds::new([candidate.id]),
			)
			.await?;
			let mut row = OidcExchanges::objects()
				.filter(OidcExchanges::field_id().eq(candidate.id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			if row.session_token_hash.as_deref() != Some(hash.as_slice())
				|| row.identity_id != Some(id.get())
				|| person.disabled_at.is_some()
				|| person.issuer != config.provider.issuer
				|| row.auth_time.is_none_or(|at| {
					aidash_domain::identity::dashboard::session_revoked(at, person.valid_since)
				}) || row.session_expires_at.is_none_or(|until| now >= until)
				|| row.session_ended_at.is_some()
				|| !desktop::live(config, &row, now, bearer.is_some())?
				|| csrf.is_some_and(|hash| row.csrf_hash.as_deref() != Some(hash.as_slice()))
			{
				return Err(Error::Unauthorized);
			}
			if req.path == "/auth/activity" {
				row.session_last_seen_at = Some(row.session_last_seen_at.unwrap_or(now).max(now));
				row.put(tx).await?;
			}
			Ok(person)
		})
		.await
}

pub async fn authenticate(store: &Store, outside: &mut OutsideTx, req: &Request) -> Result<Actor> {
	if let Some(actor) = crate::bootstrap::build::current()
		.extension
		.authenticate(store, outside, req)
		.await?
	{
		return Ok(actor);
	}
	let identity = profile(store, outside, req).await?;
	Ok(Actor {
		person: identity.id.into(),
		subject: identity.subject,
		email: identity.verified_email,
		run: None,
		script: None,
	})
}

pub fn public_origin(store: &Store) -> Result<Option<String>> {
	if let Some(origin) = crate::bootstrap::build::current()
		.extension
		.public_origin(store)?
	{
		return Ok(Some(origin));
	}
	Ok(store
		.identity
		.login
		.as_ref()
		.map(|c| c.callback.origin().ascii_serialization()))
}

pub async fn begin_browser_login(
	store: &Store,
	outside: &mut OutsideTx,
	return_to: &str,
) -> Result<Reply> {
	if let Some(reply) = crate::bootstrap::build::current()
		.extension
		.begin_browser_login(store, outside, return_to)
		.await?
	{
		return Ok(reply);
	}
	begin_login(store, outside, return_to, true).await
}

pub async fn check_identity_status(
	store: &Store,
	outside: &mut OutsideTx,
	identity_id: IdentityId,
) -> Result<()> {
	crate::bootstrap::build::current()
		.extension
		.check_identity_status(store, outside, identity_id)
		.await
}

pub async fn browser_session(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	csrf_override: Option<&str>,
) -> Result<crate::bootstrap::build::VerifiedBrowserSession> {
	if let Some(verified) = crate::bootstrap::build::current()
		.extension
		.browser_session(store, outside, req, csrf_override)
		.await?
	{
		return Ok(verified);
	}
	if req.header("authorization").is_some() {
		return Err(Error::Unauthorized);
	}
	let config = settings(store)?;
	let mutation = !matches!(req.method.as_str(), "GET" | "HEAD" | "OPTIONS");
	if mutation {
		config.origin(req)?;
	}
	let csrf_token = match csrf_override {
		Some(value) => SecretString::from(value.to_owned()),
		None if mutation => SecretString::from(
			req.header("x-aidash-csrf")
				.ok_or(Error::Unauthorized)?
				.to_owned(),
		),
		None => cookie(req, "aidash-csrf")?,
	};
	let csrf_hash = token_hash(&csrf_token);
	let session_cookie = cookie(req, "aidash-session")?;
	let now = Utc::now();
	let Principal::Person(id) = config
		.service(store)?
		.session(outside, &session_cookie, now)
		.await?
	else {
		return Err(Error::Unauthorized);
	};
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			use crate::database::lock_order::{self, SortedIds};
			lock_order::lock_rows::<lock_order::Identities, lock_order::Update>(
				tx,
				SortedIds::new([id.get()]),
			)
			.await?;
			let person = Identities::objects()
				.filter(Identities::field_id().eq(id.get()))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let hash = token_hash(&session_cookie);
			let candidate = OidcExchanges::objects()
				.filter(OidcExchanges::field_session_token_hash().eq(Some(hash.to_vec())))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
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
				.ok_or(Error::Unauthorized)?;
			let auth_time = row.auth_time.ok_or(Error::Unauthorized)?;
			if row.session_token_hash.as_deref() != Some(hash.as_slice())
				|| row.identity_id != Some(id.get())
				|| person.disabled_at.is_some()
				|| person.issuer != config.provider.issuer
				|| aidash_domain::identity::dashboard::session_revoked(
					auth_time,
					person.valid_since,
				) || row.session_expires_at.is_none_or(|until| now >= until)
				|| row.session_ended_at.is_some()
				|| !desktop::live(config, &row, now, false)?
				|| row.csrf_hash.as_deref() != Some(csrf_hash.as_slice())
			{
				return Err(Error::Unauthorized);
			}
			Ok(crate::bootstrap::build::VerifiedBrowserSession {
				identity_id: id,
				exchange_id: row.id,
				issuer: row.issuer,
				auth_time,
				provider_session: row.provider_session,
				csrf_token,
				csrf_hash,
			})
		})
		.await
}

async fn begin_login(
	store: &Store,
	outside: &mut OutsideTx,
	return_to: &str,
	direct: bool,
) -> Result<Reply> {
	let config = settings(store)?;
	let service = config.service(store)?;
	outside
		.exclusive(async || oidc::provider_metadata(&config.provider.issuer).await)
		.await?;
	let started = service.start(outside, return_to, Utc::now()).await?;
	let url = outside
		.exclusive(async || {
			config
				.provider
				.authorization_url(&config.callback, &started)
				.await
		})
		.await?;
	let mut response = if direct {
		redirect(url.as_str())?
	} else {
		Reply::json(json!({"authorization_url":url.as_str()}))?
	};
	config.set(
		&mut response,
		"aidash-login",
		started.browser.expose_secret(),
		600,
	)?;
	Ok(response)
}

/// The External Agents that can run under `isolation`, so that no screen offers another one.
pub(crate) fn runnable_harnesses_for(
	isolation: aidash_domain::external_agent::IsolationFacts,
) -> &'static [Harness] {
	if isolation.has_gateway {
		Harness::ALL
	} else if isolation.has_delegated_sandbox {
		&[Harness::Antigravity]
	} else {
		&[]
	}
}

/// The External Agents that this Deployment can run for `tenant` / `workspace`, so that no screen
/// offers another one.
fn runnable_harnesses(
	store: &Store,
	tenant: TenantId,
	workspace: Option<aidash_domain::WorkspaceId>,
) -> &'static [Harness] {
	runnable_harnesses_for(store.isolation_for(tenant, workspace))
}

/// The External Agents whose personal subscription can run isolated on this Deployment
/// for `tenant` under `isolation` (ADR 0295 OA5/OA6, M-R2-04).
pub(crate) fn subscription_harnesses_for(
	store: &Store,
	tenant: &Tenant,
	isolation: aidash_domain::external_agent::IsolationFacts,
) -> Vec<Harness> {
	if store.identity.keys.is_empty() {
		return Vec::new();
	}
	let offering = crate::store::offering();
	Harness::ALL
		.iter()
		.copied()
		.filter(|&harness| {
			ExternalAgentAuthMode::select(harness, None, tenant, offering, isolation).is_ok()
		})
		.collect()
}

/// The External Agents whose personal subscription can run isolated on this Deployment
/// for `tenant` (ADR 0295 OA5/OA6).
fn subscription_harnesses(
	store: &Store,
	tenant: &Tenant,
	workspace: Option<aidash_domain::WorkspaceId>,
) -> Vec<Harness> {
	subscription_harnesses_for(store, tenant, store.isolation_for(tenant.id, workspace))
}

fn redirect(destination: &str) -> Result<Reply> {
	let mut response = Reply::empty(StatusCode::SEE_OTHER);
	response.headers.insert(
		LOCATION,
		HeaderValue::from_str(destination)
			.map_err(|_| Error::Invalid("Invalid return URL".into()))?,
	);
	Ok(response)
}

async fn backchannel(
	store: &Store,
	outside: &mut OutsideTx,
	provider: &oidc::Settings,
	req: &Request,
) -> Result<Reply> {
	use app::sign_in::{Repository, Revocation};
	if req.body.len() > 17_000
		|| req.header("content-type").and_then(|v| v.split(';').next())
			!= Some("application/x-www-form-urlencoded")
	{
		return Err(Error::Invalid("Expected an OIDC logout form".into()));
	}
	let form = std::str::from_utf8(&req.body).map_err(|_| Error::Unauthorized)?;
	let encoded =
		Url::parse(&format!("https://localhost/?{form}")).map_err(|_| Error::Unauthorized)?;
	let mut tokens = encoded.query_pairs().filter(|(k, _)| k == "logout_token");
	let (_, token) = tokens.next().ok_or(Error::Unauthorized)?;
	if tokens.next().is_some() {
		return Err(Error::Unauthorized);
	}
	let client = reqwest::Client::builder()
		.redirect(reqwest::redirect::Policy::none())
		.build()
		.map_err(|_| Error::Unavailable("Cannot create OIDC client".into()))?;
	let payload = outside
		.exclusive(async || {
			oidc::verified_logout(&client, &provider.issuer, &provider.client_id, &token).await
		})
		.await?;
	let now = Utc::now();
	let claims = aidash_domain::identity::dashboard::logout_claims(&payload, now.timestamp())?;
	store
		.revoke(
			outside,
			Revocation::Provider {
				issuer: &provider.issuer,
				claims: &claims,
			},
			now,
		)
		.await?;
	Ok(Reply::empty(StatusCode::OK))
}

pub(crate) async fn auth(store: &Store, outside: &mut OutsideTx, req: &Request) -> Result<Reply> {
	if req.method == "GET" && req.path == "/auth/config" {
		let enabled = store.identity.login.is_some();
		let provider = store.identity.login.as_ref().map(|c| {
			if c.provider.issuer == "https://accounts.google.com" {
				"google"
			} else {
				"oidc"
			}
		});
		let mut reply =
			Reply::json(json!({"enabled":enabled,"provider":provider,"desktop_protocol":2}))?;
		reply
			.headers
			.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
		return Ok(reply);
	}
	let config = settings(store)?;
	let service = config.service(store)?;
	let mut reply = match (req.method.as_str(), req.path.as_str()) {
		("POST", "/auth/oidc/start") => {
			config.origin(req)?;
			let body = req.json()?;
			let return_to = body["return_to"].as_str().unwrap_or("/");
			begin_login(store, outside, return_to, false).await?
		}
		("GET", "/auth/connections/callback") => {
			let person = profile(store, outside, req).await?.id.into();
			if let Some(broker) = &store.connection_broker {
				broker.callback(outside, person, req).await?
			} else {
				connections::callback(store, outside, person, req).await?;
				redirect("/")?
			}
		}
		("POST", "/auth/backchannel-logout") => {
			backchannel(store, outside, &config.provider, req).await?
		}
		("POST", "/auth/activity") => {
			profile(store, outside, req).await?;
			Reply::empty(StatusCode::NO_CONTENT)
		}
		(_, path) if path.starts_with("/auth/desktop/") => {
			desktop::handle(store, outside, req, config).await?
		}
		("POST" | "GET", "/auth/oidc/callback") => {
			// An authorization-code redirect is a top-level navigation. Its
			// proof of origin is the one-use state and original browser cookie.
			let (origin, body) = if req.method == "GET" {
				(
					config.callback.origin().ascii_serialization(),
					serde_json::to_value(&req.query)?,
				)
			} else {
				(config.origin(req)?, req.json()?)
			};
			let state = SecretString::from(
				body["state"]
					.as_str()
					.ok_or(Error::Unauthorized)?
					.to_owned(),
			);
			let code =
				SecretString::from(body["code"].as_str().ok_or(Error::Unauthorized)?.to_owned());
			let browser = cookie(req, "aidash-login")?;
			let signed = service
				.callback(
					outside,
					Callback {
						origin: &origin,
						state: &state,
						browser: &browser,
						proof: &code,
					},
					Utc::now(),
				)
				.await?;
			let mut response = redirect(&signed.return_to)?;
			config.set(&mut response, "aidash-login", "", 0)?;
			config.set(
				&mut response,
				"aidash-session",
				signed.token.expose_secret(),
				config.lifetime.num_seconds(),
			)?;
			config.set(
				&mut response,
				"aidash-csrf",
				signed.csrf.expose_secret(),
				config.lifetime.num_seconds(),
			)?;
			response
		}
		("GET", "/api/session") => {
			let who = profile(store, outside, req).await?;
			let (tenant, workspace) =
				app::tenants::first_login(outside, store, who.id.into(), Utc::now()).await?;
			Reply::json(json!({
				"identity_id": who.id,
				"display_name": who.display_name,
				"email": who.verified_email,
				"default_tenant_id": tenant.id,
				"default_workspace_id": workspace.id,
				"harnesses": runnable_harnesses(store, tenant.id, Some(workspace.id)),
				"subscription_harnesses": subscription_harnesses(store, &tenant, Some(workspace.id)),
			}))?
		}
		("POST", "/auth/logout" | "/auth/logout-all") => {
			let who = profile(store, outside, req).await?;
			if req.path == "/auth/logout-all" {
				exchanges::logout_all(store, outside, who.id.into()).await?;
			} else {
				if req.header("authorization").is_some() {
					return Err(Error::Unauthorized);
				}
				let origin = config.origin(req)?;
				let token = cookie(req, "aidash-session")?;
				let csrf = SecretString::from(
					req.header("x-aidash-csrf")
						.ok_or(Error::Unauthorized)?
						.to_owned(),
				);
				service
					.logout(outside, &origin, &token, &csrf, Utc::now())
					.await?;
			}
			let mut response = Reply::empty(StatusCode::NO_CONTENT);
			config.set(&mut response, "aidash-session", "", 0)?;
			config.set(&mut response, "aidash-csrf", "", 0)?;
			response
		}
		_ => return Err(Error::NotFound("Authentication route".into())),
	};
	reply
		.headers
		.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
	Ok(reply)
}
