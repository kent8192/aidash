//! Backend-owned OIDC login and opaque dashboard sessions.
use crate::apps::identity::models::{
	AuthorizationBundle, AuthorizationCredential, DashboardDeploymentAdministratorGrant,
	DashboardIdentity, DashboardLoginTransaction, DashboardMapping, DashboardRegistrationRequest,
	DashboardSession, IdentityRestoration, database_time,
};
use crate::http::validate;
use http::header;
use reinhardt::DiError;
use reinhardt::DiResult;
use reinhardt::Injectable;
use reinhardt::InjectionContext;
use reinhardt::injectable;

use crate::{
	Error, Result,
	authorization::{
		access::Access,
		identity::{self, Actor, SubjectIdentity},
	},
	config::OidcConfig,
	federation::Federation,
};

use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use chrono::{Duration, Utc};
use openidconnect::{
	ClientId, ClientSecret, CsrfToken, Nonce, PkceCodeChallenge, RedirectUrl,
	core::{CoreAuthenticationFlow, CoreClient, CoreProviderMetadata},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub(crate) const SESSION_COOKIE: &str = "__Host-aidash-session";
pub(crate) const LOGIN_COOKIE: &str = "__Host-aidash-login";
pub(crate) const CSRF_COOKIE: &str = "aidash-csrf";
static BACKCHANNEL_CAPACITY: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

pub(crate) fn digest(value: &str) -> Vec<u8> {
	Sha256::digest(value.as_bytes()).to_vec()
}

pub(crate) fn browser_session_digest(value: &str) -> Vec<u8> {
	// Domain-separate browser bearer tokens so sessions issued before browser
	// sign-in became HTTPS-only cannot be replayed under the secure cookie name.
	let mut digest = Sha256::new();
	digest.update(b"aidash-browser-session-v2\0");
	digest.update(value.as_bytes());
	digest.finalize().to_vec()
}

pub(crate) fn random_secret() -> String {
	// Two independent UUIDv4 values provide 244 random bits.
	format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

pub(crate) fn required_config(f: &Federation) -> Result<crate::config::SessionConfig<'_>> {
	f.config.dashboard_session().ok_or(Error::NotFound(
		"dashboard sign-in is not configured".into(),
	))
}

pub(crate) fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
	headers
		.get_all(header::COOKIE)
		.iter()
		.filter_map(|value| value.to_str().ok())
		.flat_map(|value| value.split(';'))
		.find_map(|item| {
			let (key, value) = item.trim().split_once('=')?;
			(key == name).then_some(value)
		})
}

#[cfg(test)]
#[path = "../tests/oidc_headers.rs"]
mod header_tests;

fn secure_cookie<'a>(config: impl Into<crate::config::SessionConfig<'a>>) -> bool {
	config.into().public_origin.starts_with("https://")
}

pub(crate) fn cookie_name<'a>(
	base: &str,
	config: impl Into<crate::config::SessionConfig<'a>>,
) -> String {
	if secure_cookie(config) {
		base.to_owned()
	} else {
		base.trim_start_matches("__Host-").to_owned()
	}
}

pub(crate) fn set_cookie<'a>(
	response: &mut Response,
	name: &str,
	value: &str,
	config: impl Into<crate::config::SessionConfig<'a>>,
	http_only: bool,
	max_age: i64,
) -> Result<()> {
	let config = config.into();
	let mut cookie = format!(
		"{}={}; Path=/; SameSite=Lax; Max-Age={max_age}",
		cookie_name(name, config),
		value
	);
	if secure_cookie(config) {
		cookie.push_str("; Secure");
	}
	if http_only {
		cookie.push_str("; HttpOnly");
	}
	response.headers.append(
		header::SET_COOKIE,
		cookie
			.parse()
			.map_err(|_| Error::Internal("invalid session cookie".into()))?,
	);
	Ok(())
}

fn clear_cookie<'a>(
	response: &mut Response,
	name: &str,
	config: impl Into<crate::config::SessionConfig<'a>>,
	http_only: bool,
) -> Result<()> {
	set_cookie(response, name, "", config, http_only, 0)
}

pub fn no_store(response: &mut Response) {
	response.headers.insert(
		header::CACHE_CONTROL,
		"no-store".parse().expect("static header"),
	);
	response.headers.insert(
		header::REFERRER_POLICY,
		"no-referrer".parse().expect("static header"),
	);
}

async fn provider_metadata(config: &OidcConfig) -> Result<CoreProviderMetadata> {
	aidash_integrations::oidc::provider_metadata(&config.issuer)
		.await
		.map_err(Into::into)
}

/// Accepts a same-origin path to redirect the browser to after a flow.
///
/// Browsers drop tab and newline characters while parsing a URL, so
/// `/\t/host` would become the protocol-relative `//host`. Control
/// characters are refused outright, and the path must also stay on the origin
/// when parsed the way a browser parses a `Location`.
pub fn return_path(value: Option<&str>) -> Result<&str> {
	let value = value.unwrap_or("/");
	let invalid = || Error::Invalid("invalid return destination".into());
	if value.len() > 1024
		|| !value.starts_with('/')
		|| value.starts_with("//")
		|| value.contains('\\')
		|| value.chars().any(char::is_control)
	{
		return Err(invalid());
	}
	let base = reqwest::Url::parse(RETURN_BASE).expect("static base URL");
	let resolved = base.join(value).map_err(|_| invalid())?;
	if resolved.origin() != base.origin() {
		return Err(invalid());
	}
	Ok(value)
}

const RETURN_BASE: &str = "https://aidash.invalid/";

#[cfg(test)]
#[path = "../tests/oidc_return_path.rs"]
mod return_path_tests;

/// Browser sessions and ongoing runs use the same application account authority.
pub async fn refresh_active(
	f: Federation,
	stopping: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
	let authority = std::sync::Arc::new(crate::bootstrap::dashboard_authority(&f));
	let pool_size = f.store.pool.usage().max as usize;
	crate::database::provider_io::run_service("dashboard session refresh", move |outside| {
		let (authority, stopping) = (authority.clone(), stopping.clone());
		Box::pin(async move {
			aidash_runtime::dashboard::refresh_active(outside, authority, stopping, pool_size)
				.await
				.map_err(Into::into)
		})
	})
	.await
}

/// Enforces display retention while dashboard sign-in is not configured.
///
/// [`refresh_active`] enforces it on each pass when sign-in is configured.
/// Without sign-in no session is usable or still starting, so only authority
/// or a pending Registration Request retains Display Attributes.
pub async fn enforce_display_retention(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	mut stopping: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
	loop {
		let idle_seconds = f
			.config
			.dashboard_session()
			.map(|config| config.session_idle_seconds);
		let pass =
			DashboardIdentity::enforce_display_retention(outside, &f.store.pool, idle_seconds)
				.await
				.err();
		if let Some(error) = pass {
			tracing::warn!(%error, "display retention pass failed; retrying after interval");
		}
		outside
			.require_disposed("the next pass")
			.map_err(aidash_application::Error::from)?;
		if tokio::time::timeout(std::time::Duration::from_secs(60), stopping.changed())
			.await
			.is_ok() && *stopping.borrow()
		{
			return Ok(());
		}
	}
}

pub type BrowserSession = DashboardSession;

async fn session_record_from_headers(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
) -> Result<BrowserSession> {
	let config = required_config(f)?;
	let secret =
		cookie_value(headers, &cookie_name(SESSION_COOKIE, config)).ok_or(Error::Unauthorized)?;
	let session = f
		.store
		.pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			DashboardSession::from_token(tx, browser_session_digest(secret)).await
		})
		.await?;
	if session.desktop
		|| session.revoked_at.is_some()
		|| session.expires_at <= Utc::now()
		|| session.last_activity_at <= Utc::now() - Duration::seconds(config.session_idle_seconds)
	{
		return Err(Error::Unauthorized);
	}
	Ok(session)
}

pub async fn session_from_headers(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
) -> Result<BrowserSession> {
	session_from_headers_with_recheck(
		outside,
		f,
		headers,
		aidash_application::ports::accounts::Recheck::Online,
	)
	.await
}

async fn session_from_headers_with_recheck(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
	recheck: aidash_application::ports::accounts::Recheck,
) -> Result<BrowserSession> {
	let session =
		if let Some(token) = crate::apps::identity::repositories::desktop::access_token(headers) {
			crate::apps::identity::repositories::desktop::session_record(outside, f, token).await?
		} else {
			session_record_from_headers(outside, f, headers).await?
		};
	validate_session_identity_with_recheck(outside, f, session, recheck).await
}

pub(crate) async fn browser_session_from_headers(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
) -> Result<BrowserSession> {
	let session = session_record_from_headers(outside, f, headers).await?;
	validate_session_identity(outside, f, session).await
}

pub(crate) async fn validate_session_identity(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	session: BrowserSession,
) -> Result<BrowserSession> {
	validate_session_identity_with_recheck(
		outside,
		f,
		session,
		aidash_application::ports::accounts::Recheck::Online,
	)
	.await
}

pub(crate) async fn check_browser_session(
	outside: &mut aidash_application::OutsideTx,
	authority: &dyn aidash_application::ports::accounts::Authority,
	identity: Uuid,
	remote_session: Uuid,
	recheck: aidash_application::ports::accounts::Recheck,
) -> Result<()> {
	authority
		.check_interactive(outside, identity, remote_session, recheck)
		.await?;
	Ok(())
}

pub(crate) async fn check_session_online(
	authority: std::sync::Arc<dyn aidash_application::ports::accounts::Authority>,
	identity: Uuid,
	remote_session: Uuid,
	recheck: aidash_application::ports::accounts::Recheck,
) -> Result<()> {
	crate::database::provider_io::require_no_transaction("browser session check");
	crate::database::provider_io::try_isolated_root(move |outside| {
		Box::pin(async move {
			check_browser_session(
				outside,
				authority.as_ref(),
				identity,
				remote_session,
				recheck,
			)
			.await
		})
	})
	.await
	.map_err(|error| Error::Unavailable(error.to_string()))??;
	Ok(())
}

async fn validate_session_identity_with_recheck(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	session: BrowserSession,
	recheck: aidash_application::ports::accounts::Recheck,
) -> Result<BrowserSession> {
	let pool = &f.store.pool;
	let identity = pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			DashboardIdentity::find(tx, session.identity_id()).await
		})
		.await?;
	// Without common authentication no interactive check was made to stand in
	// for the origin's, so the account is checked online as before.
	let mut account_recheck = aidash_application::ports::accounts::Recheck::Online;
	if let Some(authority) = &f.config.common_auth {
		let remote_session = session
			.provider_sid
			.as_deref()
			.and_then(|sid| Uuid::parse_str(sid).ok())
			.ok_or(Error::Unauthorized)?;
		check_browser_session(
			outside,
			authority.as_ref(),
			session.identity_id(),
			remote_session,
			recheck,
		)
		.await?;
		account_recheck = recheck;
	}
	crate::bootstrap::dashboard_authority(f)
		.account_valid_with(
			outside,
			&crate::apps::identity::repositories::dashboard::account(identity),
			account_recheck,
		)
		.await?;
	// Revalidation may revoke the session. Reread it by id: a concurrent desktop
	// refresh rotates its access-token hash, which is not a revocation.
	let current = pool
		.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
			DashboardSession::find(tx, session.id).await
		})
		.await?;
	if current.revoked_at.is_some() {
		return Err(Error::Unauthorized);
	}

	Ok(session)
}

pub fn csrf_allowed<'a>(
	config: impl Into<crate::config::SessionConfig<'a>>,
	headers: &HeaderMap,
	session: &BrowserSession,
	method: &Method,
) -> bool {
	let config = config.into();
	if session.desktop {
		return crate::apps::identity::repositories::desktop::access_token(headers).is_some();
	}
	if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
		return true;
	}
	let origin = headers
		.get(header::ORIGIN)
		.and_then(|value| value.to_str().ok());
	let csrf = headers
		.get("x-aidash-csrf")
		.and_then(|value| value.to_str().ok());
	origin == Some(config.public_origin)
		&& csrf.is_some_and(|value| digest(value) == session.csrf_hash)
}

#[derive(Clone)]
pub struct BrowserOrigin {
	pub identity_id: Uuid,
	pub mapping_id: Option<Uuid>,
	pub(crate) credential: OriginCredential,
}

#[derive(Clone)]
pub(crate) enum OriginCredential {
	Session(identity::HttpSession),
	HostToken(Vec<u8>),
}

/// The browser session of a request that only a signed-in browser may make.
pub(crate) fn required_origin<T>(origin: Option<T>) -> Result<T> {
	origin.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::ActorNotAllowed,
	))
}

impl BrowserOrigin {
	pub(crate) fn host_token(identity_id: Uuid, hash: Vec<u8>) -> Self {
		Self {
			identity_id,
			mapping_id: None,
			credential: OriginCredential::HostToken(hash),
		}
	}

	pub(crate) fn session(&self) -> Result<&identity::HttpSession> {
		match &self.credential {
			OriginCredential::Session(session) => Ok(session),
			OriginCredential::HostToken(_) => Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			)),
		}
	}

	/// A browser session acting without a Mapping: as a Deployment
	/// Administrator, whose grant [`Self::require_deployment_administrator`]
	/// checks, or as the External Identity itself.
	pub(crate) fn unmapped(
		config: crate::config::SessionConfig<'_>,
		session: &BrowserSession,
	) -> Self {
		Self {
			identity_id: session.identity_id(),
			mapping_id: None,
			credential: OriginCredential::Session(http_session(config, session)),
		}
	}
}

fn http_session(
	config: crate::config::SessionConfig<'_>,
	session: &BrowserSession,
) -> identity::HttpSession {
	identity::HttpSession {
		id: session.id,
		recheck: aidash_application::ports::accounts::Recheck::Online,
		provider_session: session
			.provider_sid
			.as_deref()
			.and_then(|sid| Uuid::parse_str(sid).ok()),
		common_authority: None,
		identity_id: session.identity_id(),
		idle_seconds: session
			.desktop_idle_seconds
			.unwrap_or(config.session_idle_seconds),
		access_expires_at: session.access_expires_at,
	}
}

pub async fn actor_from_headers(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
	method: &Method,
) -> Result<(Actor, BrowserOrigin)> {
	actor_from_headers_with_recheck(
		outside,
		f,
		headers,
		method,
		aidash_application::ports::accounts::Recheck::Online,
	)
	.await
}

pub(crate) async fn stream_actor_from_headers(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
	method: &Method,
) -> Result<(Actor, BrowserOrigin)> {
	actor_from_headers_with_recheck(
		outside,
		f,
		headers,
		method,
		aidash_application::ports::accounts::Recheck::WithinT,
	)
	.await
}

async fn actor_from_headers_with_recheck(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
	method: &Method,
	recheck: aidash_application::ports::accounts::Recheck,
) -> Result<(Actor, BrowserOrigin)> {
	let config = required_config(f)?;
	let session = session_from_headers_with_recheck(outside, f, headers, recheck).await?;
	let mut http_session = http_session(config, &session);
	http_session.recheck = recheck;
	http_session.common_authority = f.config.common_auth.as_ref().map(|authority| {
		authority.clone() as std::sync::Arc<dyn aidash_application::ports::accounts::Authority>
	});
	if !csrf_allowed(config, headers, &session, method) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let selector = headers
		.get("x-aidash-context")
		.and_then(|value| value.to_str().ok())
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		))?;
	let pool = &f.store.pool;
	if selector == "deployment_administrator" {
		let granted = pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				DashboardDeploymentAdministratorGrant::enabled_for_identity(
					tx,
					session.identity_id(),
				)
				.await
			})
			.await?;
		if !granted {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		return Ok((
			Actor::DeploymentAdministrator,
			BrowserOrigin {
				identity_id: session.identity_id(),
				mapping_id: None,
				credential: OriginCredential::Session(http_session),
			},
		));
	}
	// The selector names the Mapping's Tenant, so the lookup runs in that
	// Tenant's scope and never reads across Tenants (ADR 0047).
	let (tenant, id) = aidash_domain::identity::credentials::parse_mapping_selector(selector)
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		))?;
	let (mapping, deleted) = pool
		.atomic_with(outside, &TenancyScope::Tenant(tenant.clone()), async |tx| {
			let mapping = DashboardMapping::find(tx, id).await?;
			let deleted = crate::apps::identity::repositories::tenant_deletions::is_deleted(
				tx,
				tenant.as_str(),
			)
			.await?;
			Ok((mapping, deleted))
		})
		.await?;
	let mapping = mapping.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	if mapping.identity_id() != session.identity_id()
		|| !mapping.enabled
		|| mapping.tenant != tenant.as_str()
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	// A member's browser learns that its Tenant is deleted; a desktop token,
	// like a Subject Credential, sees what an unknown Tenant would (ADR 0060).
	if deleted {
		return Err(if session.desktop {
			Error::Unauthorized
		} else {
			Error::TenantDeleted
		});
	}
	let identity = SubjectIdentity {
		http_session: Some(http_session.clone()),
		credential_id: mapping.credential_id(),
		tenant: mapping.tenant,
		subject: mapping.subject,
	};
	let lease_store = f.store.clone();
	let lease_identity = identity.clone();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			Access::scoped(outside, &lease_store, &lease_identity, async |_access| {
				Ok(())
			})
			.await
		})
	})
	.await
	.map_err(|error| Error::Conflict(error.to_string()))?;
	output.apply_refusal_note();
	output.value?;
	Ok((
		Actor::Subject(identity),
		BrowserOrigin {
			identity_id: session.identity_id(),
			mapping_id: Some(id),
			credential: OriginCredential::Session(http_session.clone()),
		},
	))
}

/// The External Identity of a valid browser session, which needs no Mapping,
/// after the CSRF check that `method` requires. For endpoints a build adds
/// that act for the person rather than for one of their Tenants.
pub async fn session_identity(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
	method: &Method,
) -> Result<Uuid> {
	let config = required_config(f)?;
	let session = session_from_headers(outside, f, headers).await?;
	if !csrf_allowed(config, headers, &session, method) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	Ok(session.identity_id())
}

/// The External Identity acting through a browser Mapping of `tenant` whose
/// subject the Tenant's own policy allows `action`. A Deployment
/// Administrator context, a Subject Credential and a Mapping of another
/// Tenant are refused.
pub async fn authorize_mapping(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
	method: &Method,
	tenant: &str,
	action: &str,
) -> Result<Uuid> {
	aidash_domain::policy::identifier(tenant)?;
	let (Actor::Subject(identity), origin) =
		actor_from_headers(outside, f, headers, method).await?
	else {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	};
	if identity.tenant != tenant {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		));
	}
	let allowed = Access::scoped(outside, &f.store, &identity, async |access| {
		let resource = access.resource("tenant", tenant, serde_json::json!({}));
		access.decide(&resource, action).await
	})
	.await?;
	if allowed {
		Ok(origin.identity_id)
	} else {
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		))
	}
}

/// The authenticated administrator whose identity is recorded by dashboard writes.
fn deployment_administrator_actor(
	origin: Option<BrowserOrigin>,
) -> Result<crate::apps::identity::models::AdministrationActor> {
	let origin = crate::dashboard_auth::required_origin(origin)?;
	Ok(
		crate::apps::identity::models::AdministrationActor::DeploymentAdministrator {
			identity: origin.identity_id,
		},
	)
}

impl Registration {
	fn with_effective_status(mut self) -> Self {
		if self.status == "pending" && self.expires_at <= Utc::now() {
			self.status = "expired".into();
		}
		self
	}
}

pub use crate::apps::identity::serializers::oidc::MappingView;
pub(crate) use crate::apps::identity::serializers::oidc::{
	AdminIdentityPage, AdminMapping, AdminMappingPage, Approval, ApprovedMapping,
	BackchannelLogout, CallbackQuery, Configuration, DeploymentAdministratorGrant,
	DeploymentAdministratorGrantInput, IdentityView, LoginQuery, MappingRevision, Registration,
	SessionView,
};

use http::{HeaderMap, Method};
use reinhardt::Response;

#[derive(Clone)]
pub struct DashboardSessions {
	pub(crate) runtime: Federation,
}

#[injectable(scope = "request")]
pub async fn provide_sessions(#[inject] runtime: Federation) -> DashboardSessions {
	DashboardSessions { runtime }
}

impl DashboardSessions {
	pub(crate) async fn configuration(&self) -> Result<Configuration> {
		let f = self.runtime.clone();
		Ok(Configuration {
			enabled: f.config.dashboard_session().is_some(),
			desktop_protocol: 2,
			provider: if let Some(sign_in) = &f.config.sign_in {
				sign_in.kind()
			} else if f.config.oidc.as_ref().is_none_or(OidcConfig::is_google) {
				"google"
			} else {
				"oidc"
			},
			login_url: f.config.dashboard_session().map(|_| "/auth/login"),
		})
	}
	pub(crate) async fn login(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
		query: LoginQuery,
	) -> Result<Response> {
		let f = self.runtime.clone();
		if let Some(sign_in) = &f.config.sign_in {
			return sign_in.login(outside, &f, headers, query).await;
		}
		let config = f.config.oidc.as_ref().ok_or(Error::Unauthorized)?;
		let destination = return_path(query.return_to.as_deref())?;
		let browser = cookie_value(&headers, &cookie_name(LOGIN_COOKIE, config))
			.map(str::to_owned)
			.unwrap_or_else(random_secret);
		let callback = format!("{}/auth/callback", config.public_origin);
		let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
		let state = CsrfToken::new_random();
		let nonce = Nonce::new_random();
		let state_hash = digest(state.secret());
		let redirect_uri = RedirectUrl::new(callback.clone())
			.map_err(|_| Error::Invalid("invalid OIDC callback URI".into()))?;
		let reservation = DashboardLoginTransaction::build()
			.state_hash(crate::apps::identity::models::byte_key::ByteKey(
				state_hash.clone(),
			))
			.browser_hash(digest(&browser))
			.nonce(nonce.secret().clone())
			.pkce_verifier(verifier.secret().clone())
			.return_to(destination)
			.callback_uri(callback)
			.expires_at(Utc::now() + Duration::minutes(5))
			.started_at(None)
			.issuer(None)
			.finish();
		let pool = &f.store.pool;
		reservation.reserve(outside, pool).await?;
		let metadata = match provider_metadata(config).await {
			Ok(metadata) => metadata,
			Err(error) => {
				if let Err(cleanup_error) = pool
					.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
						DashboardLoginTransaction::release(tx, state_hash).await
					})
					.await
				{
					tracing::warn!(%cleanup_error, "failed to release pending OIDC login reservation");
				}
				return Err(error);
			}
		};
		let client = CoreClient::from_provider_metadata(
			metadata,
			ClientId::new(config.client_id.clone()),
			Some(ClientSecret::new(config.client_secret.clone())),
		)
		.set_redirect_uri(redirect_uri);
		let (url, _, _) = client
			.authorize_url(
				CoreAuthenticationFlow::AuthorizationCode,
				move || state.clone(),
				move || nonce.clone(),
			)
			.set_pkce_challenge(challenge)
			.url();
		let mut response = Response::temporary_redirect_preserve_method(url.as_str());
		set_cookie(&mut response, LOGIN_COOKIE, &browser, config, true, 300)?;
		no_store(&mut response);
		Ok(response)
	}
	pub(crate) async fn callback(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
		query: CallbackQuery,
	) -> Result<Response> {
		let f = self.runtime.clone();
		let config = f.config.oidc.as_ref().ok_or(Error::Unauthorized)?;
		let browser = cookie_value(&headers, &cookie_name(LOGIN_COOKIE, config))
			.ok_or(Error::Unauthorized)?;
		let pool = &f.store.pool;
		let transaction =
			DashboardLoginTransaction::consume(outside, pool, digest(&query.state)).await?;
		if transaction.expires_at <= Utc::now()
			|| transaction.browser_hash != digest(browser)
			|| transaction.callback_uri != format!("{}/auth/callback", config.public_origin)
		{
			return Err(Error::Unauthorized);
		}
		let metadata = provider_metadata(config).await?;
		let (sign_in, provider_sid) = if let Some(authority) = &f.config.common_auth {
			let login = aidash_integrations::authentication::exchange_source(
				&crate::bootstrap::oidc_settings(config),
				metadata,
				&aidash_integrations::oidc::PendingLogin {
					callback_uri: &transaction.callback_uri,
					pkce_verifier: &transaction.pkce_verifier,
					nonce: &transaction.nonce,
				},
				query.code,
				authority,
			)
			.await?;
			let source = DashboardIdentity::register_source(
				outside,
				pool,
				&login.sign_in,
				login.identity_id,
			)
			.await?;
			if source.id != login.identity_id {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			(login.sign_in, Some(login.product_session_id.to_string()))
		} else {
			exchange_identity(config, metadata, &transaction, query.code).await?
		};
		let identity = crate::bootstrap::dashboard_authority(&f)
			.admit_login(
				outside,
				&mut crate::bootstrap::dashboard_login(
					pool.clone(),
					f.config.deployment.as_str(),
					f.config.dashboard_policy(),
				),
				&sign_in,
			)
			.await?;
		let secret = random_secret();
		let csrf = random_secret();
		let previous = cookie_value(&headers, &cookie_name(SESSION_COOKIE, config))
			.map(browser_session_digest);
		DashboardSession::start(
			outside,
			pool,
			identity.id,
			(browser_session_digest(&secret), digest(&csrf)),
			provider_sid,
			sign_in.auth_time,
			config.session_absolute_seconds,
			previous,
		)
		.await?;
		let mut response =
			Response::new(http::StatusCode::SEE_OTHER).with_location(&transaction.return_to);
		set_cookie(
			&mut response,
			SESSION_COOKIE,
			&secret,
			config,
			true,
			config.session_absolute_seconds,
		)?;
		set_cookie(
			&mut response,
			CSRF_COOKIE,
			&csrf,
			config,
			false,
			config.session_absolute_seconds,
		)?;
		no_store(&mut response);
		Ok(response)
	}
	pub(crate) async fn session_info(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
	) -> Result<Response> {
		let f = self.runtime.clone();
		let session = session_from_headers(outside, &f, &headers).await?;
		let sign_in_method_prompt = if let (Some(authority), Some(config), Some(remote)) = (
			&f.config.common_auth,
			&f.config.oidc,
			session
				.provider_sid
				.as_deref()
				.and_then(|sid| Uuid::parse_str(sid).ok()),
		) {
			if matches!(
				authority
					.sign_in_method_count(session.identity_id(), remote)
					.await,
				Ok(Some(1))
			) {
				reqwest::Url::parse(&config.issuer)
					.ok()
					.and_then(|url| url.join("/settings/account").ok())
					.map(
						|url| crate::apps::identity::serializers::oidc::SignInMethodPrompt {
							identity_id: session.identity_id(),
							account_url: url.to_string(),
						},
					)
			} else {
				None
			}
		} else {
			None
		};
		let pool = &f.store.pool;
		let external = pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				DashboardIdentity::find(tx, session.identity_id()).await
			})
			.await?;
		let policy = f.config.dashboard_policy();
		// Existing sessions receive the same one-time provisioning as a fresh
		// verified callback, without changing pending shared enrollment.
		if policy
			.as_ref()
			.is_some_and(|policy| policy.provisions_personal(&external.issuer))
		{
			crate::apps::identity::repositories::personal_tenant::provision(
				outside,
				pool,
				f.config.deployment.as_str(),
				external.id,
			)
			.await?;
		}
		// The identity's Mappings in every Tenant, which the Tenant switcher lists.
		let scope = TenancyScope::Deployment(DeploymentScopeReason::IdentityTenants);
		let (
			personal,
			mappings,
			active,
			deployment_administrator,
			labels,
			deleted_tenants,
			personal_tenant_deleted,
		) = pool
			.atomic_with(outside, &scope, async |tx| {
				let personal =
					crate::apps::identity::repositories::personal_tenant::of(tx, external.id)
						.await?;
				let mappings = DashboardMapping::enabled_for_identity(tx, external.id)
					.await?
					.into_iter()
					.filter(|mapping| {
						identity::require_dashboard_mapping(
							policy.as_ref(),
							&external.issuer,
							&mapping.tenant,
						)
						.is_ok()
					})
					.collect::<Vec<_>>();
				let active = AuthorizationCredential::active_ids(
					tx,
					mappings
						.iter()
						.map(|mapping| mapping.credential_id)
						.collect(),
				)
				.await?;
				let deployment_administrator =
					DashboardDeploymentAdministratorGrant::enabled_for_identity(
						tx,
						session.identity_id(),
					)
					.await?;
				let labels = crate::apps::identity::repositories::tenants::labels(
					tx,
					mappings
						.iter()
						.map(|mapping| mapping.tenant.clone())
						.collect(),
				)
				.await?;
				let mut tenants: Vec<String> = mappings
					.iter()
					.map(|mapping| mapping.tenant.clone())
					.collect();
				tenants.extend(personal.clone());
				let deletions =
					crate::apps::identity::repositories::tenant_deletions::current_of(tx, tenants)
						.await?;
				let mut deleted = Vec::new();
				let now = database_time(tx).await?;
				// One read for the policies of every deleted Tenant.
				let bundles = if deletions.is_empty() {
					std::collections::BTreeMap::new()
				} else {
					<AuthorizationBundle as reinhardt::db::orm::Model>::objects()
						.filter(
							AuthorizationBundle::field_tenant()
								.is_in(deletions.keys().cloned().collect::<Vec<_>>()),
						)
						.all_with_db(tx)
						.await?
						.into_iter()
						.filter_map(|row| {
							serde_json::from_value::<aidash_domain::policy::PolicyBundle>(
								row.document.0,
							)
							.ok()
							.map(|bundle| (row.tenant, bundle))
						})
						.collect()
				};
				for mapping in mappings
					.iter()
					.filter(|m| deletions.contains_key(&m.tenant))
				{
					let deletion = &deletions[&mapping.tenant];
					let bundle = bundles.get(&mapping.tenant);
					deleted.push(
						crate::apps::identity::serializers::tenants::DeletedTenantView {
							tenant: mapping.tenant.clone(),
							label: labels.get(&mapping.tenant).cloned().flatten(),
							mapping_id: mapping.id,
							personal: personal.as_deref() == Some(mapping.tenant.as_str()),
							purge_after: deletion.purge_after,
							// Restoring locks the Mapping's credential as valid.
							restorable: active.contains(&mapping.credential_id)
								&& bundle.is_some_and(|bundle| {
									may_restore(
										bundle,
										&mapping.subject,
										f.config.deployment.as_str(),
									)
								}) && deletion.rule().is_ok_and(|rule| {
								aidash_domain::identity::tenancy::deletion::restorable(
								&rule,
								aidash_domain::identity::tenancy::deletion::Actor::TenantAdministrator,
								now,
							)
							}),
						},
					);
				}
				let personal_deleted = personal
					.as_ref()
					.is_some_and(|tenant| deletions.contains_key(tenant));
				let mappings = mappings
					.into_iter()
					.filter(|mapping| !deletions.contains_key(&mapping.tenant))
					.collect::<Vec<_>>();
				Ok((
					personal,
					mappings,
					active,
					deployment_administrator,
					labels,
					deleted,
					personal_deleted,
				))
			})
			.await?;
		let mut response = Response::ok().with_json(
			&(SessionView {
				id: session.id,
				sign_in_method_prompt,
				personal_account: personal.is_some(),
				tenant_creation: crate::apps::identity::services::tenants::creation_offered(
					&f,
					&external.issuer,
					external.disabled_at.is_some(),
				),
				invitations: f.config.tenancy.invitations,
				deleted_tenants,
				// Asking for a new one needs the Tenancy Rules that provide one.
				personal_tenant_deleted: personal_tenant_deleted
					&& policy
						.as_ref()
						.is_some_and(|policy| policy.provisions_personal(&external.issuer)),
				deployment_administrator,
				mappings: mappings
					.into_iter()
					.map(|row| MappingView {
						id: row.id,
						personal: personal.as_deref() == Some(row.tenant.as_str())
							&& row.subject == aidash_domain::identity::tenancy::OWNER,
						credential_active: active.contains(&row.credential_id),
						label: labels.get(&row.tenant).cloned().flatten(),
						tenant: row.tenant,
						subject: row.subject,
					})
					.collect(),
			}),
		)?;
		no_store(&mut response);
		Ok(response)
	}
	pub(crate) async fn registration_status(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
	) -> Result<Response> {
		let f = self.runtime.clone();
		let idle_seconds = required_config(&f)?.session_idle_seconds;
		let session = session_from_headers(outside, &f, &headers).await?;
		let pool = &f.store.pool;
		DashboardIdentity::enforce_identity_retention(
			outside,
			pool,
			session.identity_id(),
			Some(idle_seconds),
		)
		.await?;
		let latest = pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				DashboardRegistrationRequest::latest(tx, session.identity_id()).await
			})
			.await?;
		let mut response =
			Response::ok().with_json(&(latest.map(Registration::with_effective_status)))?;
		no_store(&mut response);
		Ok(response)
	}
	pub(crate) async fn registration_create(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
	) -> Result<Registration> {
		let f = &self.runtime;
		let config = required_config(f)?;
		let session = session_from_headers(outside, f, &headers).await?;
		if !csrf_allowed(config, &headers, &session, &Method::POST) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let pool = &f.store.pool;
		// A restricted identity's request is addressed to its Tenant; otherwise
		// only Deployment Administrators decide it.
		let identity = pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				DashboardIdentity::find(tx, session.identity_id()).await
			})
			.await?;
		let tenant = f
			.config
			.dashboard_policy()
			.and_then(|policy| policy.issuers.restriction(&identity.issuer));
		DashboardRegistrationRequest::submit(outside, pool, session.identity_id(), tenant).await
	}
	pub(crate) async fn admin_registrations(
		&self,
		outside: &mut aidash_application::OutsideTx,
		page: AdminMappingPage,
	) -> Result<Vec<crate::apps::identity::serializers::oidc::PendingRegistration>> {
		DashboardRegistrationRequest::pending(outside, &self.runtime.store.pool, page.offset).await
	}
	pub(crate) async fn admin_identity(
		&self,
		outside: &mut aidash_application::OutsideTx,
		id: Uuid,
	) -> Result<IdentityView> {
		Ok(self
			.runtime
			.store
			.pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				DashboardIdentity::find(tx, id).await
			})
			.await?
			.contract())
	}
	pub(crate) async fn admin_restore_identity(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Option<BrowserOrigin>,
		id: Uuid,
	) -> Result<http::StatusCode> {
		let origin = crate::dashboard_auth::required_origin(actor)?;
		let pool = &self.runtime.store.pool;
		if let Some(authority) = &self.runtime.config.common_auth {
			let policy = self
				.runtime
				.config
				.dashboard_policy()
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotGranted,
				))?;
			// Nothing holds the administrator's grant during the call below. The
			// restoration is recorded first, so that whatever ends this request,
			// one that is not confirmed afterwards is withdrawn.
			let (row, restoration) = pool
				.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
					origin.require_deployment_administrator(tx, true).await?;
					let row = DashboardIdentity::find(tx, id).await?;
					policy.require_identity(&row.issuer)?;
					let restoration = IdentityRestoration::begin(tx, id).await?;
					Ok((row, restoration))
				})
				.await?;
			// This product-admin RPC is separate from AccountAdministration.
			// The authentication server must freshly verify the original upstream.
			let restored = authority
				.restore_identity(
					id,
					restoration,
					"Cloud Deployment Administrator restored source identity".into(),
				)
				.await
				.map_err(Error::from);
			let confirmed = match restored {
				Ok(()) => {
					let scope = TenancyScope::Deployment(DeploymentScopeReason::IdentityStatus);
					pool.atomic_with(outside, &scope, async |tx| {
						origin.require_deployment_administrator(tx, true).await?;
						IdentityRestoration::confirm(tx, id, restoration).await?;
						if row.disabled_at.is_some() {
							DashboardIdentity::restore_common(tx, id, Utc::now()).await?;
						}
						Ok(())
					})
					.await
				}
				// The service answered that it changed nothing.
				Err(error) if error.is_forbidden() || matches!(error, Error::Unauthorized) => {
					IdentityRestoration::withdrawn(outside, pool, id, restoration).await?;
					return Err(error);
				}
				Err(error) => Err(error),
			};
			if let Err(error) = confirmed {
				if withdraw_restoration(outside, pool, authority, id, restoration)
					.await
					.is_err()
				{
					tracing::warn!("an unconfirmed identity restoration is withdrawn later");
				}
				return Err(error);
			}
			self.runtime.notify.notify_waiters();
			return Ok(http::StatusCode::NO_CONTENT);
		}
		crate::bootstrap::dashboard_authority_as(&self.runtime, Some(origin))
			.restore(outside, id)
			.await?;
		Ok(http::StatusCode::NO_CONTENT)
	}
	pub(crate) async fn admin_identities(
		&self,
		outside: &mut aidash_application::OutsideTx,
		page: AdminIdentityPage,
	) -> Result<Vec<IdentityView>> {
		self.runtime
			.store
			.pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				DashboardIdentity::page(tx, page.offset).await
			})
			.await
	}
	pub(crate) async fn admin_mappings(
		&self,
		outside: &mut aidash_application::OutsideTx,
		page: AdminMappingPage,
	) -> Result<Vec<AdminMapping>> {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::DeploymentAdministratorList);
		self.runtime
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				DashboardMapping::page(tx, page.offset).await
			})
			.await
	}
	pub(crate) async fn admin_approve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Option<BrowserOrigin>,
		id: Uuid,
		input: Approval,
	) -> Result<ApprovedMapping> {
		validate(&input)?;
		let origin = actor.clone();
		let actor = deployment_administrator_actor(actor)?;
		// As for a Tenant Administrator: a previous owner's connection is
		// retired only for an approval refused for that alone (ADR 0007).
		let mut retired = false;
		loop {
			let result = DashboardRegistrationRequest::approve(
				outside,
				&self.runtime.store.pool,
				id,
				Approval {
					tenant: input.tenant.clone(),
					subject: input.subject.clone(),
					groups: input.groups.clone(),
				},
				Default::default(),
				&actor,
				origin.as_ref(),
				digest(&random_secret()),
				self.runtime.config.dashboard_policy(),
			)
			.await;
			if retired
				|| !result.as_ref().is_err_and(
					crate::apps::identity::repositories::plan_connections::refused_shared_holder,
				) {
				return result;
			}
			crate::apps::identity::services::plan_connections::retire_unmapped(
				outside,
				&self.runtime,
				&input.tenant,
				&input.subject,
				&actor.decision_actor(),
			)
			.await?;
			retired = true;
		}
	}
	pub(crate) async fn admin_reject(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Option<BrowserOrigin>,
		id: Uuid,
	) -> Result<Registration> {
		// Bearer Deployment Administrators may reject requests left from a removed sign-in configuration.
		let idle_seconds = self
			.runtime
			.config
			.dashboard_session()
			.map(|config| config.session_idle_seconds);
		let origin = actor.clone();
		DashboardRegistrationRequest::reject(
			outside,
			&self.runtime.store.pool,
			id,
			&deployment_administrator_actor(actor)?,
			origin.as_ref(),
			idle_seconds,
		)
		.await
	}
	pub(crate) async fn admin_erase_display(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Option<BrowserOrigin>,
		id: Uuid,
	) -> Result<IdentityView> {
		let origin = actor.clone();
		DashboardIdentity::erase_display(
			outside,
			&self.runtime.store.pool,
			id,
			origin.as_ref(),
			deployment_administrator_actor(actor)?.decision_actor(),
		)
		.await
	}
	pub(crate) async fn deployment_administrator_grant(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Option<BrowserOrigin>,
		id: Uuid,
		input: DeploymentAdministratorGrantInput,
	) -> Result<DeploymentAdministratorGrant> {
		validate(&input)?;
		let origin = crate::dashboard_auth::required_origin(actor)?;
		DashboardDeploymentAdministratorGrant::change_enabled(
			outside,
			&self.runtime.store.pool,
			id,
			Some(&origin),
			input.enabled,
			input.expected_revision,
		)
		.await
	}
	pub(crate) async fn deployment_administrator_grants(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<DeploymentAdministratorGrant>> {
		self.runtime
			.store
			.pool
			.atomic_with(outside, &TenancyScope::NoTenant, async |tx| {
				DashboardDeploymentAdministratorGrant::list(tx).await
			})
			.await
	}
	pub(crate) async fn admin_disable_mapping(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Option<BrowserOrigin>,
		id: Uuid,
		input: MappingRevision,
	) -> Result<http::StatusCode> {
		validate(&input)?;
		let origin = actor.clone();
		let actor = deployment_administrator_actor(actor)?;
		DashboardMapping::disable(
			outside,
			&self.runtime.store.pool,
			id,
			input.expected_revision,
			&actor,
			origin.as_ref(),
		)
		.await?;
		crate::apps::identity::services::plan_connections::retire_disabled_mapping(
			outside,
			&self.runtime,
			id,
			&actor.decision_actor(),
		)
		.await;
		Ok(http::StatusCode::NO_CONTENT)
	}
	pub(crate) async fn logout(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
	) -> Result<Response> {
		let f = self.runtime.clone();
		let config = required_config(&f)?;
		let session = if let Some(token) =
			crate::apps::identity::repositories::desktop::access_token(&headers)
		{
			crate::apps::identity::repositories::desktop::session_record(outside, &f, token).await?
		} else {
			session_record_from_headers(outside, &f, &headers).await?
		};
		if !csrf_allowed(config, &headers, &session, &Method::POST) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		DashboardSession::revoke(outside, &f.store.pool, session.id, false).await?;
		if let Some(authority) = &f.config.common_auth
			&& let Some(remote) = session
				.provider_sid
				.as_deref()
				.and_then(|sid| Uuid::parse_str(sid).ok())
		{
			authority
				.forget_session(session.identity_id(), remote)
				.await;
		}
		let mut response = Response::new(http::StatusCode::NO_CONTENT);
		clear_cookie(&mut response, SESSION_COOKIE, config, true)?;
		clear_cookie(&mut response, CSRF_COOKIE, config, false)?;
		no_store(&mut response);
		Ok(response)
	}
	pub(crate) async fn activity(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
	) -> Result<http::StatusCode> {
		let f = self.runtime.clone();
		let config = required_config(&f)?;
		let session = session_from_headers(outside, &f, &headers).await?;
		if !csrf_allowed(config, &headers, &session, &Method::POST) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		DashboardSession::record_activity(outside, &f.store.pool, session.id).await?;
		Ok(http::StatusCode::NO_CONTENT)
	}
	pub(crate) async fn logout_all(
		&self,
		outside: &mut aidash_application::OutsideTx,
		headers: HeaderMap,
	) -> Result<Response> {
		let f = self.runtime.clone();
		let config = required_config(&f)?;
		let session = if let Some(token) =
			crate::apps::identity::repositories::desktop::access_token(&headers)
		{
			crate::apps::identity::repositories::desktop::session_record(outside, &f, token).await?
		} else {
			session_record_from_headers(outside, &f, &headers).await?
		};
		if !csrf_allowed(config, &headers, &session, &Method::POST) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		if let Some(authority) = &f.config.common_auth {
			let remote = session
				.provider_sid
				.as_deref()
				.and_then(|sid| Uuid::parse_str(sid).ok())
				.ok_or(Error::Unauthorized)?;
			authority.revoke_all_sessions(remote).await?;
		}
		DashboardSession::revoke(outside, &f.store.pool, session.identity_id(), true).await?;
		if let Some(authority) = &f.config.common_auth {
			authority.forget_identity(session.identity_id()).await;
		}
		let mut response = Response::new(http::StatusCode::NO_CONTENT);
		clear_cookie(&mut response, SESSION_COOKIE, config, true)?;
		clear_cookie(&mut response, CSRF_COOKIE, config, false)?;
		no_store(&mut response);
		Ok(response)
	}
	pub(crate) async fn backchannel_logout(
		&self,
		outside: &mut aidash_application::OutsideTx,
		body: BackchannelLogout,
	) -> Result<http::StatusCode> {
		let f = self.runtime.clone();
		required_config(&f)?;
		let _admission = BACKCHANNEL_CAPACITY
			.try_acquire()
			.map_err(|_| Error::RateLimited)?;
		aidash_application::authorization::dashboard::backchannel_logout(
			outside,
			&crate::bootstrap::dashboard_logout(&f),
			&body.logout_token,
		)
		.await?;
		Ok(http::StatusCode::OK)
	}
}

#[async_trait::async_trait]
impl Injectable for BrowserOrigin {
	async fn inject(ctx: &InjectionContext) -> DiResult<Self> {
		ctx.get_http_request()
			.and_then(|request| request.extensions.get::<Self>())
			.ok_or_else(|| DiError::NotFound("browser origin".into()))
	}
}

async fn exchange_identity(
	config: &OidcConfig,
	metadata: CoreProviderMetadata,
	transaction: &DashboardLoginTransaction,
	code: String,
) -> Result<(aidash_domain::identity::dashboard::SignIn, Option<String>)> {
	aidash_integrations::oidc::exchange_identity(
		&crate::bootstrap::oidc_settings(config),
		metadata,
		&aidash_integrations::oidc::PendingLogin {
			callback_uri: &transaction.callback_uri,
			pkce_verifier: &transaction.pkce_verifier,
			nonce: &transaction.nonce,
		},
		code,
	)
	.await
	.map_err(Into::into)
}

/// Undoes a restoration that no administrator confirmed. A confirmation whose
/// answer was lost left no record, and is kept.
async fn withdraw_restoration(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
	authority: &aidash_integrations::authentication::Client,
	identity: Uuid,
	restoration: Uuid,
) -> Result<()> {
	if !IdentityRestoration::withdraw(outside, pool, identity, restoration).await? {
		return Ok(());
	}
	authority
		.withdraw_restoration(
			identity,
			restoration,
			"the Deployment Administrator's grant was not confirmed after the restoration".into(),
		)
		.await?;
	IdentityRestoration::withdrawn(outside, pool, identity, restoration).await
}

/// Withdraws the restorations whose request stopped before it settled them, and
/// those whose withdrawal failed. Returns how many are left for a later pass.
pub async fn settle_restorations(
	outside: &mut aidash_application::OutsideTx,
	runtime: &Federation,
) -> Result<usize> {
	let Some(authority) = &runtime.config.common_auth else {
		return Ok(0);
	};
	let pool = &runtime.store.pool;
	let mut failed = 0;
	for row in IdentityRestoration::unsettled(outside, pool).await? {
		let settled = withdraw_restoration(
			outside,
			pool,
			authority,
			row.identity_id,
			row.restoration_id,
		)
		.await;
		failed += usize::from(settled.is_err());
	}
	Ok(failed)
}

/// Evidence that a Deployment Administrator's identity, grant, and session or
/// host token were checked (and share-locked when requested) in the wrapped
/// transaction.
pub(crate) struct CheckedDeploymentAdministrator<'a>(&'a mut crate::database::native::Transaction);

impl CheckedDeploymentAdministrator<'_> {
	pub(crate) fn executor(&mut self) -> &mut crate::database::native::Transaction {
		self.0
	}
}

impl BrowserOrigin {
	pub(crate) async fn prove_deployment_administrator<'a>(
		&self,
		tx: &'a mut crate::database::native::Transaction,
		lock: bool,
	) -> Result<CheckedDeploymentAdministrator<'a>> {
		self.require_deployment_administrator(&mut **tx, lock)
			.await?;
		Ok(CheckedDeploymentAdministrator(tx))
	}

	pub(crate) async fn require_deployment_administrator(
		&self,
		tx: &mut dyn TransactionExecutor,
		lock: bool,
	) -> Result<()> {
		if self.mapping_id.is_some() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let (status, revision) = deployment_administrator_grant(tx, self.identity_id, lock).await?;
		match &self.credential {
			OriginCredential::Session(session) => {
				if session.common_authority.is_some() {
					if status.2.is_some() {
						return Err(Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::ActorNotAllowed,
						));
					}
				} else {
					identity::validate_dashboard_status(Some(status))?;
				}
				session.current(tx, lock).await
			}
			OriginCredential::HostToken(hash) => {
				if status.2.is_some() {
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ActorNotAllowed,
					));
				}
				crate::apps::identity::services::deployment_administrator_token::current(
					tx,
					hash,
					self.identity_id,
					revision,
					lock,
				)
				.await
			}
		}
	}
}

/// Grant mutations lock the identity before the grant. Credential checks
/// retain that order and hold the shared locks through protected writes.
pub(crate) async fn deployment_administrator_grant(
	tx: &mut dyn TransactionExecutor,
	identity: Uuid,
	lock: bool,
) -> Result<(identity::IdentityValidity, i64)> {
	let identity_query = Query::select()
		.columns(["issuer", "last_valid_at", "disabled_at"].map(Alias::new))
		.from(Alias::new("dashboard_identities"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(identity)))
		.to_owned();
	let status = if lock {
		crate::database::lock_order::queries::query_optional_columns(
			tx,
			crate::database::lock_order::LockResource::DashboardIdentities,
			vec![crate::database::lock_order::LockKey::Uuid(identity)],
			crate::database::lock_order::LockMode::Share,
			None,
			identity_query,
			&["issuer", "last_valid_at", "disabled_at"],
		)
		.await?
	} else {
		crate::database::native::query_as(&identity_query.to_string(PostgresQueryBuilder))
			.columns(&["issuer", "last_valid_at", "disabled_at"])
			.fetch_optional(&mut *tx)
			.await?
	}
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::AuthorityChanged,
	))?;
	let grant_query = Query::select()
		.column(Alias::new("revision"))
		.from(Alias::new("dashboard_deployment_administrator_grants"))
		.and_where(Expr::col(Alias::new("identity_id")).eq(Expr::value(identity)))
		.and_where(Expr::col(Alias::new("enabled")).eq(true))
		.to_owned();
	let revision = if lock {
		crate::database::lock_order::scalar_optional(
			tx,
			crate::database::lock_order::LockResource::DashboardDeploymentAdministratorGrants,
			vec![crate::database::lock_order::LockKey::Uuid(identity)],
			crate::database::lock_order::LockMode::Share,
			None,
			grant_query,
		)
		.await?
	} else {
		crate::database::native::query_scalar(&grant_query.to_string(PostgresQueryBuilder))
			.scalar_optional(tx)
			.await?
	}
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	Ok((status, revision))
}

use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

/// Whether `subject` may restore its deleted Tenant under the policy the
/// Tenant was deleted with, for offering the action; restoring rechecks it in
/// the same environment.
fn may_restore(bundle: &aidash_domain::policy::PolicyBundle, subject: &str, node_id: &str) -> bool {
	bundle
		.subjects
		.get(subject)
		.is_some_and(|entry| entry.enabled)
		&& bundle
			.evaluate(&aidash_domain::policy::Evaluation {
				subject: subject.into(),
				action: aidash_domain::identity::tenancy::TENANT_DELETE.into(),
				resource: aidash_domain::policy::Resource {
					tenant: bundle.tenant.clone(),
					kind: "tenant".into(),
					id: bundle.tenant.clone(),
					attributes: serde_json::json!({}),
				},
				environment: serde_json::json!({"node_id": node_id, "transport": "api"}),
			})
			.allowed
}
