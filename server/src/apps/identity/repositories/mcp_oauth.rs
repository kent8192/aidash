//! The Deployment's own OAuth authorization server for MCP clients (#1207,
//! ADR 0166). Dedicated and Self-hosted Deployments sign MCP clients in with
//! their existing dashboard sign-in; on Cloud the shared Authentication Server
//! does it instead, so these endpoints refuse there.
//!
//! An MCP session is a native `dashboard_sessions` row, like a Desktop
//! session, so logout everywhere, identity checks and idle and absolute
//! lifetimes apply to it unchanged. `mcp_sessions` records which client holds
//! it, and its access tokens carry their own prefix so that only `/mcp`
//! accepts them.
use crate::apps::identity::serializers::mcp_oauth::*;
use crate::apps::identity::services::oidc::{
	self, BrowserSession, CSRF_COOKIE, cookie_value, digest, random_secret, required_config,
};
use crate::database::native::{Transaction, query as execute_query, query_as, query_scalar};
use crate::{Error, Result, federation::Federation};
use aidash_application::{OutsideTx, tenancy::TenancyScope};
use aidash_domain::identity::mcp_clients::{
	self, ACCESS_PREFIX, Lifetimes, REFRESH_PREFIX, Refresh, SuccessorState,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use http::{HeaderMap, header};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SelectStatement,
};
use reinhardt::{Response, StatusCode};
use sha2::{Digest, Sha256};
use uuid::Uuid;

fn table(name: &str) -> Alias {
	Alias::new(name)
}

/// Pending authorization requests across the Deployment, the same bound as
/// Desktop sign-in.
const MAX_PENDING_REQUESTS: i64 = 10_000;

const SESSION_COLUMNS: [&str; 13] = [
	"id",
	"identity_id",
	"csrf_hash",
	"last_activity_at",
	"expires_at",
	"revoked_at",
	"desktop",
	"desktop_idle_seconds",
	"access_expires_at",
	"created_at",
	"provider_sid",
	"auth_time",
	"token_hash",
];

/// The lifetimes this Deployment gives MCP clients.
fn lifetimes() -> Result<Lifetimes> {
	fn seconds(key: &str, default: i64) -> Result<i64> {
		std::env::var(key)
			.ok()
			.map(|value| value.parse::<i64>())
			.transpose()
			.map_err(|_| Error::Invalid(format!("invalid {key}")))
			.map(|value| value.unwrap_or(default))
	}
	let default = Lifetimes::default();
	Ok(Lifetimes::new(
		seconds("AIDASH_MCP_ACCESS_SECONDS", default.access)?,
		seconds("AIDASH_MCP_IDLE_SECONDS", default.idle)?,
		seconds("AIDASH_MCP_ABSOLUTE_SECONDS", default.absolute)?,
	)?)
}

/// The `/mcp` resource URL of this Deployment.
pub(crate) fn resource(origin: &str) -> String {
	format!("{origin}/mcp")
}

/// The Protected Resource Metadata URL that `/mcp` names in its challenges.
pub(crate) fn resource_metadata(origin: &str) -> String {
	format!("{origin}/.well-known/oauth-protected-resource/mcp")
}

/// On Cloud the shared Authentication Server signs MCP clients in (ADR 0166),
/// so this server's endpoints refuse.
fn own_server(f: &Federation) -> Result<crate::config::SessionConfig<'_>> {
	if f.config.common_auth.is_some() {
		return Err(Error::NotFound(
			"MCP clients sign in through the shared Authentication Server on this Deployment"
				.into(),
		));
	}
	required_config(f)
}

/// An MCP access token in the `Authorization` header, if there is one.
pub(crate) fn access_token(headers: &HeaderMap) -> Option<&str> {
	let token = headers
		.get(header::AUTHORIZATION)?
		.to_str()
		.ok()?
		.strip_prefix("Bearer ")?;
	token.starts_with(ACCESS_PREFIX).then_some(token)
}

pub(crate) fn authorization_server_metadata(f: &Federation) -> Result<AuthorizationServerMetadata> {
	let config = own_server(f)?;
	let origin = config.public_origin;
	Ok(AuthorizationServerMetadata {
		issuer: origin.to_owned(),
		authorization_endpoint: format!("{origin}/oauth/authorize"),
		token_endpoint: format!("{origin}/oauth/token"),
		revocation_endpoint: format!("{origin}/oauth/revoke"),
		response_types_supported: vec!["code".into()],
		response_modes_supported: vec!["query".into()],
		grant_types_supported: vec!["authorization_code".into(), "refresh_token".into()],
		code_challenge_methods_supported: vec!["S256".into()],
		token_endpoint_auth_methods_supported: vec!["none".into()],
		revocation_endpoint_auth_methods_supported: vec!["none".into()],
		client_id_metadata_document_supported: true,
		authorization_response_iss_parameter_supported: true,
	})
}

pub(crate) fn protected_resource_metadata(f: &Federation) -> Result<ProtectedResourceMetadata> {
	let config = required_config(f)?;
	let origin = config.public_origin;
	// On Cloud the dashboard's OIDC issuer is the shared Authentication Server.
	let issuer = match (&f.config.common_auth, &f.config.oidc) {
		(Some(_), Some(oidc)) => oidc.issuer.clone(),
		_ => origin.to_owned(),
	};
	Ok(ProtectedResourceMetadata {
		resource: resource(origin),
		authorization_servers: vec![issuer],
		bearer_methods_supported: vec!["header".into()],
		resource_name: "Aidash".into(),
	})
}

fn valid_challenge(challenge: &str) -> bool {
	challenge.len() == 43
		&& URL_SAFE_NO_PAD
			.decode(challenge)
			.is_ok_and(|value| value.len() == 32)
}

/// Starts an authorization: validates the request and the client's metadata
/// document, records it, and sends the browser on to the consent page.
/// Nothing is redirected to the client before its redirect URI is checked
/// against its own document.
pub(crate) async fn authorize(
	outside: &mut OutsideTx,
	f: &Federation,
	input: AuthorizeQuery,
) -> Result<Response> {
	let config = own_server(f)?;
	let client = mcp_clients::client_id(&input.client_id)?;
	if input.response_type != "code" {
		return Err(Error::Invalid("response_type must be code".into()));
	}
	if input.code_challenge_method.as_deref() != Some("S256")
		|| !valid_challenge(&input.code_challenge)
	{
		return Err(Error::Invalid("an S256 code_challenge is required".into()));
	}
	if input
		.state
		.as_deref()
		.is_some_and(|state| state.len() > mcp_clients::MAX_STATE)
	{
		return Err(Error::Invalid("state is longer than 512 bytes".into()));
	}
	let resource = resource(config.public_origin);
	if input
		.resource
		.as_deref()
		.is_some_and(|value| value != resource)
	{
		return Err(Error::Invalid(format!("resource must be {resource}")));
	}
	let destination = f.store.keyless.destination(client.as_str())?;
	let body = aidash_integrations::client_metadata::fetch(
		&aidash_integrations::client_metadata::clients()?,
		destination,
		client.as_str(),
	)
	.await?;
	let metadata = mcp_clients::metadata(client.as_str(), &body)?;
	if !mcp_clients::redirect_registered(&metadata.redirect_uris, &input.redirect_uri) {
		return Err(Error::Invalid(
			"redirect_uri is not listed in the client metadata document".into(),
		));
	}
	let id = f
		.store
		.pool
		.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
			// Serialize bounded admission across replicas using a transaction-owned lock.
			crate::database::lock_order::advisory_xact(
				tx.as_mut(),
				crate::database::lock_order::LockResource::AdvisoryMcpOauth,
				crate::database::lock_order::LockKey::Int(714_234_282),
				vec![Expr::value(714_234_282_i64).into()],
			)
			.await?;
			let prune = Query::delete()
				.from_table(table("mcp_authorization_requests"))
				.and_where(Expr::col(table("expires_at")).lt(Expr::cust("clock_timestamp()")))
				.to_string(PostgresQueryBuilder);
			execute_query(&prune).execute(&mut **tx).await?;
			let count = Query::select()
				.expr(Expr::cust("count(*)"))
				.from(table("mcp_authorization_requests"))
				.to_string(PostgresQueryBuilder);
			let count: i64 = query_scalar(&count).scalar_one(&mut **tx).await?;
			if count >= MAX_PENDING_REQUESTS {
				return Err(Error::RateLimited);
			}
			let id = Uuid::new_v4();
			let insert = Query::insert()
				.into_table(table("mcp_authorization_requests"))
				.columns(
					[
						"id",
						"client_id",
						"client_name",
						"redirect_uri",
						"state",
						"challenge",
						"resource",
						"origin",
						"expires_at",
					]
					.map(table),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::cust("$1"))
						.expr(Expr::cust("$2"))
						.expr(Expr::cust("$3"))
						.expr(Expr::cust("$4"))
						.expr(Expr::cust("$5"))
						.expr(Expr::cust("$6"))
						.expr(Expr::cust("$7"))
						.expr(Expr::cust("$8"))
						.expr(Expr::cust("clock_timestamp()+interval '10 minutes'"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder);
			execute_query(&insert)
				.bind(id)
				.bind(metadata.client_id)
				.bind(metadata.client_name)
				.bind(input.redirect_uri)
				.bind(input.state)
				.bind(input.code_challenge)
				.bind(resource)
				.bind(config.public_origin)
				.execute(&mut **tx)
				.await?;
			Ok(id)
		})
		.await?;
	Ok(Response::new(StatusCode::SEE_OTHER).with_location(&format!("/oauth/consent?request={id}")))
}

#[derive(serde::Deserialize)]
struct Pending {
	id: Uuid,
	client_id: String,
	client_name: String,
	redirect_uri: String,
	state: Option<String>,
	origin: String,
	browser_session_id: Option<Uuid>,
	code_hash: Option<Vec<u8>>,
	expires_at: DateTime<Utc>,
}

crate::native_record!(Pending {
	id,
	client_id,
	client_name,
	redirect_uri,
	state,
	origin,
	browser_session_id,
	code_hash,
	expires_at
});

const PENDING_COLUMNS: [&str; 9] = [
	"id",
	"client_id",
	"client_name",
	"redirect_uri",
	"state",
	"origin",
	"browser_session_id",
	"code_hash",
	"expires_at",
];

fn escape(value: &str) -> String {
	value
		.replace('&', "&amp;")
		.replace('<', "&lt;")
		.replace('>', "&gt;")
		.replace('"', "&quot;")
		.replace('\'', "&#39;")
}

/// Shows the person which client asks to act as them, after binding the
/// request to their browser session. A person who is not signed in is sent
/// to sign in and back.
pub(crate) async fn consent_page(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: HeaderMap,
	input: ConsentQuery,
) -> Result<Response> {
	let config = own_server(f)?;
	let query = Query::select()
		.columns(PENDING_COLUMNS.map(table))
		.from(table("mcp_authorization_requests"))
		.and_where(Expr::col(table("id")).eq(Expr::value(input.request)))
		.to_string(PostgresQueryBuilder);
	let pending: Pending = query_as(&query)
		.fetch_optional(f.store.pool.in_scope_with(outside, &TenancyScope::NoTenant))
		.await?
		.ok_or(Error::Unauthorized)?;
	if pending.expires_at <= Utc::now()
		|| pending.origin != config.public_origin
		|| pending.code_hash.is_some()
	{
		return Err(Error::Unauthorized);
	}
	let session = match oidc::browser_session_from_headers(outside, f, &headers).await {
		Ok(session) => session,
		Err(Error::Unauthorized) => {
			return Ok(Response::new(StatusCode::SEE_OTHER).with_location(&format!(
				"/auth/login?return_to=%2Foauth%2Fconsent%3Frequest%3D{}",
				input.request
			)));
		}
		Err(error) => return Err(error),
	};
	let csrf = cookie_value(&headers, CSRF_COOKIE).ok_or(Error::Unauthorized)?;
	if digest(csrf) != session.csrf_hash {
		return Err(Error::Unauthorized);
	}
	let bind = Query::update()
		.table(table("mcp_authorization_requests"))
		.value_expr(table("browser_session_id"), Expr::value(session.id))
		.and_where(Expr::col(table("id")).eq(Expr::value(pending.id)))
		.and_where(
			Expr::col(table("browser_session_id"))
				.is_null()
				.or(Expr::col(table("browser_session_id")).eq(Expr::value(session.id))),
		)
		.to_string(PostgresQueryBuilder);
	if execute_query(&bind)
		.execute(f.store.pool.in_scope_with(outside, &TenancyScope::NoTenant))
		.await?
		.rows_affected()
		!= 1
	{
		return Err(Error::Unauthorized);
	}
	let redirect = mcp_clients::redirect_uri(&pending.redirect_uri)?;
	let redirect_origin = redirect.origin().ascii_serialization();
	let client_host = reqwest::Url::parse(&pending.client_id)
		.ok()
		.and_then(|url| url.host_str().map(str::to_owned))
		.unwrap_or_default();
	// Only server-generated ids and CSRF values and HTML-escaped text are
	// interpolated. Preserve Origin on the same-origin form POST.
	let html = format!(
		"<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"same-origin\"><title>Allow an MCP client</title><h1>Allow {name} to use Aidash as you?</h1><p><strong>{name}</strong> (published at {host}) asks to reach Aidash at {origin} through MCP, with your identity and permissions. It may start work with your Agents, follow it, and answer their approvals and questions in your name.</p><p>After you allow it, you are returned to {redirect}. You can revoke this client at any time from your MCP clients list.</p><form method=\"post\" action=\"/oauth/consent\"><input type=\"hidden\" name=\"request\" value=\"{request}\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\"><button type=\"submit\" name=\"decision\" value=\"allow\">Allow</button> <button type=\"submit\" name=\"decision\" value=\"deny\">Deny</button></form></html>",
		name = escape(&pending.client_name),
		host = escape(&client_host),
		origin = escape(config.public_origin),
		redirect = escape(&redirect_origin),
		request = pending.id,
		csrf = escape(csrf),
	);
	Ok(Response::new(StatusCode::OK)
		.with_header("Content-Type", "text/html; charset=utf-8")
		.with_header("Cache-Control", "no-store")
		.with_header(
			"Content-Security-Policy",
			&format!(
				"default-src 'none'; form-action 'self' {redirect_origin}; frame-ancestors 'none'; base-uri 'none'"
			),
		)
		.with_body(html.into_bytes()))
}

/// Records the person's decision and returns the browser to the client with
/// a code, or with `access_denied`.
pub(crate) async fn consent(
	outside: &mut OutsideTx,
	f: &Federation,
	headers: HeaderMap,
	input: Consent,
) -> Result<Response> {
	let config = own_server(f)?;
	let session = oidc::browser_session_from_headers(outside, f, &headers).await?;
	if headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(config.public_origin)
		|| digest(&input.csrf) != session.csrf_hash
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let allow = match input.decision.as_str() {
		"allow" => true,
		"deny" => false,
		_ => return Err(Error::Invalid("decision must be allow or deny".into())),
	};
	let callback = f
		.store
		.pool
		.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
			let code = random_secret();
			let mine = Condition::all()
				.add(Expr::col(table("id")).eq(Expr::value(input.request)))
				.add(Expr::col(table("browser_session_id")).eq(Expr::value(session.id)))
				.add(Expr::col(table("code_hash")).is_null())
				.add(Expr::col(table("expires_at")).gt(Expr::cust("clock_timestamp()")))
				.add(Expr::col(table("origin")).eq(Expr::value(config.public_origin)));
			let pending: Pending = if allow {
				let update = Query::update()
					.table(table("mcp_authorization_requests"))
					.value_expr(table("code_hash"), Expr::value(digest(&code)))
					.value_expr(
						table("expires_at"),
						Expr::cust("clock_timestamp()+interval '60 seconds'"),
					)
					.cond_where(mine)
					.returning(PENDING_COLUMNS.map(table))
					.to_string(PostgresQueryBuilder);
				query_as(&update).fetch_optional(&mut **tx).await?
			} else {
				let delete = Query::delete()
					.from_table(table("mcp_authorization_requests"))
					.cond_where(mine)
					.returning(PENDING_COLUMNS.map(table))
					.to_string(PostgresQueryBuilder);
				query_as(&delete).fetch_optional(&mut **tx).await?
			}
			.ok_or(Error::Unauthorized)?;
			let mut callback = mcp_clients::redirect_uri(&pending.redirect_uri)?;
			{
				let mut pairs = callback.query_pairs_mut();
				if allow {
					pairs.append_pair("code", &code);
				} else {
					pairs.append_pair("error", "access_denied");
				}
				if let Some(state) = &pending.state {
					pairs.append_pair("state", state);
				}
				pairs.append_pair("iss", config.public_origin);
			}
			Ok(callback)
		})
		.await?;
	Ok(Response::new(StatusCode::SEE_OTHER).with_location(callback.as_str()))
}

/// Token endpoint failures in the OAuth error form (RFC 6749 section 5.2).
pub(crate) enum TokenError {
	InvalidRequest(&'static str),
	InvalidGrant,
	UnsupportedGrantType,
	Server(Error),
}

impl From<Error> for TokenError {
	fn from(error: Error) -> Self {
		match error {
			Error::Unauthorized | Error::ForbiddenBecause(_) => Self::InvalidGrant,
			other => Self::Server(other),
		}
	}
}

impl TokenError {
	pub(crate) fn response(self) -> reinhardt::http::ViewResult<Response> {
		let (status, code, description) = match self {
			Self::InvalidRequest(why) => (StatusCode::BAD_REQUEST, "invalid_request", why),
			Self::InvalidGrant => (
				StatusCode::BAD_REQUEST,
				"invalid_grant",
				"the grant is invalid, expired, revoked or was issued to another client",
			),
			Self::UnsupportedGrantType => (
				StatusCode::BAD_REQUEST,
				"unsupported_grant_type",
				"only authorization_code and refresh_token are supported",
			),
			Self::Server(error) => return crate::http::response(Err(error)),
		};
		let body = serde_json::json!({"error": code, "error_description": description});
		Ok(Response::new(status)
			.with_header("Content-Type", "application/json")
			.with_header("Cache-Control", "no-store")
			.with_body(body.to_string().into_bytes()))
	}
}

pub(crate) async fn token(
	outside: &mut OutsideTx,
	f: &Federation,
	input: TokenRequest,
) -> std::result::Result<Tokens, TokenError> {
	own_server(f)?;
	match input.grant_type.as_str() {
		"authorization_code" => exchange(outside, f, input).await,
		"refresh_token" => refresh(outside, f, input).await,
		_ => Err(TokenError::UnsupportedGrantType),
	}
}

async fn exchange(
	outside: &mut OutsideTx,
	f: &Federation,
	input: TokenRequest,
) -> std::result::Result<Tokens, TokenError> {
	let config = required_config(f)?;
	let lifetimes = lifetimes()?;
	let (Some(code), Some(verifier), Some(redirect_uri), Some(client_id)) = (
		input.code.as_deref(),
		input.code_verifier.as_deref(),
		input.redirect_uri.as_deref(),
		input.client_id.as_deref(),
	) else {
		return Err(TokenError::InvalidRequest(
			"code, code_verifier, redirect_uri and client_id are required",
		));
	};
	if !(43..=128).contains(&verifier.len()) {
		return Err(TokenError::InvalidGrant);
	}
	let resource = resource(config.public_origin);
	if input
		.resource
		.as_deref()
		.is_some_and(|value| value != resource)
	{
		return Err(TokenError::InvalidRequest(
			"resource must be this Deployment's /mcp",
		));
	}
	let proof = Condition::all()
		.add(Expr::col(table("code_hash")).eq(Expr::value(digest(code))))
		.add(Expr::col(table("challenge")).eq(Expr::value(
			URL_SAFE_NO_PAD.encode(Sha256::digest(verifier)),
		)))
		.add(Expr::col(table("redirect_uri")).eq(Expr::value(redirect_uri)))
		.add(Expr::col(table("client_id")).eq(Expr::value(client_id)))
		.add(Expr::col(table("origin")).eq(Expr::value(config.public_origin)))
		.add(Expr::col(table("expires_at")).gt(Expr::cust("clock_timestamp()")));
	let lookup = Query::select()
		.column(table("browser_session_id"))
		.from(table("mcp_authorization_requests"))
		.cond_where(proof.clone())
		.to_string(PostgresQueryBuilder);
	let browser_id = query_scalar::<Option<Uuid>>(&lookup)
		.scalar_optional(f.store.pool.in_scope_with(outside, &TenancyScope::NoTenant))
		.await?
		.flatten()
		.ok_or(TokenError::InvalidGrant)?;
	let browser = browser_session(outside, f, browser_id).await?;
	if !browser_current(&browser, &config) {
		return Err(TokenError::InvalidGrant);
	}
	let identity_id = browser.identity_id();
	// Provider validation may use pooled connections; finish it before taking
	// a transaction connection.
	oidc::validate_session_identity(outside, f, browser).await?;
	let tokens = f
		.store
		.pool
		.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
			super::desktop::lock_identity(
				tx,
				identity_id,
				crate::database::lock_order::LockMode::Share,
			)
			.await?;
			// Consume the proof atomically; concurrent exchanges issue at most one session.
			let take = Query::delete()
				.from_table(table("mcp_authorization_requests"))
				.cond_where(proof)
				.returning(PENDING_COLUMNS.map(table))
				.to_string(PostgresQueryBuilder);
			let pending: Pending = query_as(&take)
				.fetch_optional(&mut **tx)
				.await?
				.ok_or(Error::Unauthorized)?;
			if pending.browser_session_id != Some(browser_id) {
				return Err(Error::Unauthorized);
			}
			let browser = locked_browser_session(tx, browser_id).await?;
			if browser.identity_id() != identity_id || !browser_current(&browser, &config) {
				return Err(Error::Unauthorized);
			}
			let session_id = Uuid::new_v4();
			let tokens = Tokens::bearer(
				format!("{ACCESS_PREFIX}{}", random_secret()),
				format!("{REFRESH_PREFIX}{}", random_secret()),
				lifetimes.access,
			);
			let insert = Query::insert()
				.into_table(table("dashboard_sessions"))
				.columns(
					[
						"id",
						"identity_id",
						"token_hash",
						"csrf_hash",
						"created_at",
						"last_activity_at",
						"expires_at",
						"desktop",
						"desktop_idle_seconds",
						"access_expires_at",
						"provider_sid",
						"auth_time",
					]
					.map(table),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::cust("$1"))
						.expr(Expr::cust("$2"))
						.expr(Expr::cust("$3"))
						.expr(Expr::cust("$4"))
						.expr(Expr::cust("clock_timestamp()"))
						.expr(Expr::cust("clock_timestamp()"))
						.expr(Expr::cust("clock_timestamp()+make_interval(secs => $5)"))
						.expr(Expr::val(true))
						.expr(Expr::cust("$6"))
						.expr(Expr::cust("clock_timestamp()+make_interval(secs => $7)"))
						.expr(Expr::val(browser.provider_sid.clone()))
						.expr(Expr::val(browser.auth_time))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder);
			execute_query(&insert)
				.bind(session_id)
				.bind(identity_id)
				.bind(digest(&tokens.access_token))
				.bind(digest(&random_secret()))
				.bind(lifetimes.absolute as f64)
				.bind(lifetimes.idle)
				.bind(lifetimes.access as f64)
				.execute(&mut **tx)
				.await?;
			let record = Query::insert()
				.into_table(table("mcp_sessions"))
				.columns(["id", "session_id", "client_id", "client_name", "created_at"].map(table))
				.from_subquery(
					Query::select()
						.expr(Expr::cust("$1"))
						.expr(Expr::cust("$1"))
						.expr(Expr::cust("$2"))
						.expr(Expr::cust("$3"))
						.expr(Expr::cust("clock_timestamp()"))
						.to_owned(),
				)
				.to_string(PostgresQueryBuilder);
			execute_query(&record)
				.bind(session_id)
				.bind(pending.client_id)
				.bind(pending.client_name)
				.execute(&mut **tx)
				.await?;
			insert_refresh(tx, session_id, &tokens.refresh_token).await?;
			Ok(tokens)
		})
		.await?;
	Ok(tokens)
}

fn browser_current(browser: &BrowserSession, config: &crate::config::SessionConfig<'_>) -> bool {
	!browser.desktop
		&& browser.revoked_at.is_none()
		&& browser.expires_at > Utc::now()
		&& browser.last_activity_at > Utc::now() - Duration::seconds(config.session_idle_seconds)
}

async fn browser_session(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	id: Uuid,
) -> Result<BrowserSession> {
	query_as(&browser_session_query(id).to_string(PostgresQueryBuilder))
		.fetch_optional(f.store.pool.in_scope_with(outside, &TenancyScope::NoTenant))
		.await?
		.ok_or(Error::Unauthorized)
}

async fn locked_browser_session(tx: &mut Transaction, id: Uuid) -> Result<BrowserSession> {
	crate::database::lock_order::queries::query_optional_as(
		&mut **tx,
		crate::database::lock_order::LockResource::DashboardSessions,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Share,
		None,
		browser_session_query(id),
	)
	.await?
	.ok_or(Error::Unauthorized)
}

fn browser_session_query(id: Uuid) -> SelectStatement {
	Query::select()
		.columns(SESSION_COLUMNS.map(table))
		.from(table("dashboard_sessions"))
		.and_where(Expr::col(table("id")).eq(Expr::value(id)))
		.to_owned()
}

async fn insert_refresh(tx: &mut Transaction, session: Uuid, token: &str) -> Result<()> {
	let insert = Query::insert()
		.into_table(table("mcp_refresh_credentials"))
		.columns(["token_hash", "session_id", "created_at"].map(table))
		.from_subquery(
			Query::select()
				.expr(Expr::cust("$1"))
				.expr(Expr::cust("$2"))
				.expr(Expr::cust("clock_timestamp()"))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	execute_query(&insert)
		.bind(digest(token))
		.bind(session)
		.execute(&mut **tx)
		.await?;
	Ok(())
}

async fn refresh(
	outside: &mut OutsideTx,
	f: &Federation,
	input: TokenRequest,
) -> std::result::Result<Tokens, TokenError> {
	let lifetimes = lifetimes()?;
	let (Some(presented), Some(client_id)) =
		(input.refresh_token.as_deref(), input.client_id.as_deref())
	else {
		return Err(TokenError::InvalidRequest(
			"refresh_token and client_id are required",
		));
	};
	if !presented.starts_with(REFRESH_PREFIX) {
		return Err(TokenError::InvalidGrant);
	}
	let lookup = Query::select()
		.column((table("mcp_refresh_credentials"), table("session_id")))
		.from(table("mcp_refresh_credentials"))
		.inner_join(
			table("mcp_sessions"),
			Expr::col((table("mcp_sessions"), table("session_id")))
				.equals((table("mcp_refresh_credentials"), table("session_id"))),
		)
		.and_where(
			Expr::col((table("mcp_refresh_credentials"), table("token_hash")))
				.eq(Expr::value(digest(presented))),
		)
		.and_where(
			Expr::col((table("mcp_sessions"), table("client_id"))).eq(Expr::value(client_id)),
		)
		.to_string(PostgresQueryBuilder);
	let id: Uuid = query_scalar(&lookup)
		.scalar_optional(f.store.pool.in_scope_with(outside, &TenancyScope::NoTenant))
		.await?
		.ok_or(TokenError::InvalidGrant)?;
	let candidate = browser_session(outside, f, id).await?;
	let identity_id = candidate.identity_id();
	oidc::validate_session_identity(outside, f, candidate).await?;
	let tokens = f
		.store
		.pool
		.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
			super::desktop::lock_identity(
				tx,
				identity_id,
				crate::database::lock_order::LockMode::Share,
			)
			.await?;
			// orm-query-exception: the row is read under a FOR UPDATE lock.
			let query = Query::select()
				.columns(SESSION_COLUMNS.map(table))
				.from(table("dashboard_sessions"))
				.and_where(Expr::col(table("id")).eq(Expr::value(id)))
				.to_owned();
			let session: BrowserSession = crate::database::lock_order::queries::query_optional_as(
				tx.as_mut(),
				crate::database::lock_order::LockResource::DashboardSessions,
				vec![crate::database::lock_order::LockKey::Uuid(id)],
				crate::database::lock_order::LockMode::Update,
				None,
				query,
			)
			.await?
			.ok_or(Error::Unauthorized)?;
			if session.identity_id() != identity_id {
				return Err(Error::Unauthorized);
			}
			valid_session(&session, false)?;
			let successor = Query::select()
				.column(table("successor_hash"))
				.from(table("mcp_refresh_credentials"))
				.and_where(Expr::col(table("token_hash")).eq(Expr::value(digest(presented))))
				.and_where(Expr::col(table("session_id")).eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder);
			let successor: Option<Vec<u8>> = query_scalar(&successor)
				.scalar_optional(&mut **tx)
				.await?
				.ok_or(Error::Unauthorized)?;
			let state = match &successor {
				None => None,
				Some(hash) => {
					let used = Query::select()
						.column(table("successor_hash"))
						.from(table("mcp_refresh_credentials"))
						.and_where(Expr::col(table("token_hash")).eq(Expr::value(hash.clone())))
						.to_string(PostgresQueryBuilder);
					let used: Option<Option<Vec<u8>>> =
						query_scalar(&used).scalar_optional(&mut **tx).await?;
					Some(match used {
						Some(None) => {
							// A lost response is recoverable only shortly after the
							// successor was issued; later, the old token is a replay.
							let recent = Query::select()
								.expr(Expr::cust(format!(
									"created_at > clock_timestamp() - make_interval(secs => {})",
									mcp_clients::RECOVERY_SECONDS
								)))
								.from(table("mcp_refresh_credentials"))
								.and_where(
									Expr::col(table("token_hash")).eq(Expr::value(hash.clone())),
								)
								.to_string(PostgresQueryBuilder);
							if query_scalar::<bool>(&recent).scalar_one(&mut **tx).await? {
								SuccessorState::Unused
							} else {
								SuccessorState::Stale
							}
						}
						// Used, or already replaced: either way the old token was replayed.
						_ => SuccessorState::Used,
					})
				}
			};
			let next = format!("{REFRESH_PREFIX}{}", random_secret());
			match mcp_clients::refresh(state) {
				Refresh::Revoke => {
					revoke(tx, id).await?;
					return Ok(None);
				}
				Refresh::Recover => {
					let drop = Query::delete()
						.from_table(table("mcp_refresh_credentials"))
						.and_where(
							Expr::col(table("token_hash"))
								.eq(Expr::value(successor.unwrap_or_default())),
						)
						.to_string(PostgresQueryBuilder);
					execute_query(&drop).execute(&mut **tx).await?;
				}
				Refresh::Issue => {}
			}
			insert_refresh(tx, id, &next).await?;
			let link = Query::update()
				.table(table("mcp_refresh_credentials"))
				.value_expr(table("successor_hash"), Expr::value(digest(&next)))
				.and_where(Expr::col(table("token_hash")).eq(Expr::value(digest(presented))))
				.to_string(PostgresQueryBuilder);
			execute_query(&link).execute(&mut **tx).await?;
			let tokens = Tokens::bearer(
				format!("{ACCESS_PREFIX}{}", random_secret()),
				next,
				lifetimes.access,
			);
			let update = Query::update()
				.table(table("dashboard_sessions"))
				.value_expr(
					table("token_hash"),
					Expr::value(digest(&tokens.access_token)),
				)
				.value_expr(
					table("access_expires_at"),
					Expr::cust("clock_timestamp()+make_interval(secs => $1)"),
				)
				.value_expr(table("last_activity_at"), Expr::cust("clock_timestamp()"))
				.and_where(Expr::col(table("id")).eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder);
			execute_query(&update)
				.bind(lifetimes.access as f64)
				.execute(&mut **tx)
				.await?;
			Ok(Some(tokens))
		})
		.await?;
	tokens.ok_or(TokenError::InvalidGrant)
}

async fn revoke(tx: &mut Transaction, id: Uuid) -> Result<()> {
	let query = Query::update()
		.table(table("dashboard_sessions"))
		.value_expr(table("revoked_at"), Expr::cust("clock_timestamp()"))
		.and_where(Expr::col(table("id")).eq(Expr::value(id)))
		.and_where(Expr::col(table("revoked_at")).is_null())
		.to_string(PostgresQueryBuilder);
	execute_query(&query).execute(&mut **tx).await?;
	Ok(())
}

/// RFC 7009 revocation: a refresh or access token of an MCP session ends
/// that session. Unknown tokens are not an error.
pub(crate) async fn revoke_token(
	outside: &mut OutsideTx,
	f: &Federation,
	input: RevocationRequest,
) -> Result<()> {
	own_server(f)?;
	let column = if input.token.starts_with(REFRESH_PREFIX) {
		Query::select()
			.column(table("session_id"))
			.from(table("mcp_refresh_credentials"))
			.and_where(Expr::col(table("token_hash")).eq(Expr::value(digest(&input.token))))
			.to_string(PostgresQueryBuilder)
	} else if input.token.starts_with(ACCESS_PREFIX) {
		Query::select()
			.column((table("mcp_sessions"), table("session_id")))
			.from(table("mcp_sessions"))
			.inner_join(
				table("dashboard_sessions"),
				Expr::col((table("dashboard_sessions"), table("id")))
					.equals((table("mcp_sessions"), table("session_id"))),
			)
			.and_where(
				Expr::col((table("dashboard_sessions"), table("token_hash")))
					.eq(Expr::value(digest(&input.token))),
			)
			.to_string(PostgresQueryBuilder)
	} else {
		return Ok(());
	};
	f.store
		.pool
		.scoped_with(outside, &TenancyScope::NoTenant, async |tx| {
			if let Some(id) = query_scalar::<Uuid>(&column)
				.scalar_optional(&mut **tx)
				.await?
			{
				revoke(tx, id).await?;
			}
			Ok(())
		})
		.await
}

fn valid_session(session: &BrowserSession, access: bool) -> Result<()> {
	let state = aidash_domain::identity::desktop::Session {
		desktop: session.desktop,
		revoked_at: session.revoked_at,
		expires_at: session.expires_at,
		last_activity_at: session.last_activity_at,
		idle_seconds: session.desktop_idle_seconds,
		access_expires_at: session.access_expires_at,
	};
	if !state.current(Utc::now(), access) {
		return Err(Error::Unauthorized);
	}
	Ok(())
}

/// The session behind an MCP access token, with the client that holds it.
/// Only MCP sessions qualify, so a Desktop or browser token never passes.
pub(crate) async fn session_record(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	token: &str,
) -> Result<(BrowserSession, McpClient)> {
	if !token.starts_with(ACCESS_PREFIX) {
		return Err(Error::Unauthorized);
	}
	let query = Query::select()
		.columns(SESSION_COLUMNS.map(table))
		.from(table("dashboard_sessions"))
		.and_where(Expr::col(table("token_hash")).eq(Expr::value(digest(token))))
		.to_string(PostgresQueryBuilder);
	let session: BrowserSession = query_as(&query)
		.fetch_optional(f.store.pool.in_scope_with(outside, &TenancyScope::NoTenant))
		.await?
		.ok_or(Error::Unauthorized)?;
	valid_session(&session, true)?;
	let client = Query::select()
		.columns(["client_id", "client_name"].map(table))
		.from(table("mcp_sessions"))
		.and_where(Expr::col(table("session_id")).eq(Expr::value(session.id)))
		.to_string(PostgresQueryBuilder);
	let client: McpClient = query_as(&client)
		.fetch_optional(f.store.pool.in_scope_with(outside, &TenancyScope::NoTenant))
		.await?
		.ok_or(Error::Unauthorized)?;
	Ok((session, client))
}

/// The MCP clients the signed-in person has authorized and not revoked.
pub(crate) async fn list_clients(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
) -> Result<Vec<AuthorizedClient>> {
	let session = oidc::browser_session_from_headers(outside, f, headers).await?;
	let query = Query::select()
		.expr_as(
			Expr::col((table("dashboard_sessions"), table("id"))),
			table("id"),
		)
		.column((table("mcp_sessions"), table("client_id")))
		.column((table("mcp_sessions"), table("client_name")))
		.expr_as(
			Expr::col((table("dashboard_sessions"), table("created_at"))),
			table("created_at"),
		)
		.expr_as(
			Expr::col((table("dashboard_sessions"), table("last_activity_at"))),
			table("last_used_at"),
		)
		.expr_as(
			Expr::col((table("dashboard_sessions"), table("expires_at"))),
			table("expires_at"),
		)
		.from(table("mcp_sessions"))
		.inner_join(
			table("dashboard_sessions"),
			Expr::col((table("dashboard_sessions"), table("id")))
				.equals((table("mcp_sessions"), table("session_id"))),
		)
		.and_where(
			Expr::col((table("dashboard_sessions"), table("identity_id")))
				.eq(Expr::value(session.identity_id())),
		)
		.and_where(Expr::col((table("dashboard_sessions"), table("revoked_at"))).is_null())
		.and_where(
			Expr::col((table("dashboard_sessions"), table("expires_at")))
				.gt(Expr::cust("clock_timestamp()")),
		)
		.order_by(
			(table("dashboard_sessions"), table("created_at")),
			reinhardt::query::Order::Desc,
		)
		.to_string(PostgresQueryBuilder);
	query_as(&query)
		.fetch_all(f.store.pool.in_scope_with(outside, &TenancyScope::NoTenant))
		.await
}

/// Revokes one of the signed-in person's MCP clients.
pub(crate) async fn revoke_client(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	headers: &HeaderMap,
	id: Uuid,
) -> Result<()> {
	let config = required_config(f)?;
	let session = oidc::browser_session_from_headers(outside, f, headers).await?;
	if !oidc::csrf_allowed(config, headers, &session, &http::Method::DELETE) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	let query = Query::update()
		.table(table("dashboard_sessions"))
		.value_expr(table("revoked_at"), Expr::cust("clock_timestamp()"))
		.and_where(Expr::col(table("id")).eq(Expr::value(id)))
		.and_where(Expr::col(table("identity_id")).eq(Expr::value(session.identity_id())))
		.and_where(Expr::col(table("revoked_at")).is_null())
		.and_where(
			Expr::col(table("id")).in_subquery(
				Query::select()
					.column(table("session_id"))
					.from(table("mcp_sessions"))
					.to_owned(),
			),
		)
		.to_string(PostgresQueryBuilder);
	let done = execute_query(&query)
		.execute(f.store.pool.in_scope_with(outside, &TenancyScope::NoTenant))
		.await?
		.rows_affected();
	if done != 1 {
		return Err(Error::NotFound("MCP client not found".into()));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use rstest::rstest;

	#[rstest]
	#[case("Bearer aidash_mcp_abc", Some("aidash_mcp_abc"))]
	#[case("Bearer aidash_desktop_abc", None)]
	#[case("aidash_mcp_abc", None)]
	fn only_mcp_bearer_tokens_are_mcp_access_tokens(
		#[case] value: &str,
		#[case] expected: Option<&str>,
	) {
		let mut headers = HeaderMap::new();
		headers.insert(header::AUTHORIZATION, value.parse().unwrap());
		assert_eq!(access_token(&headers), expected);
	}

	#[rstest]
	fn challenges_are_s256_digests() {
		let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(b"verifier"));
		assert!(valid_challenge(&digest));
		assert!(!valid_challenge("short"));
	}

	#[rstest]
	fn resource_urls_name_the_mcp_entrance() {
		assert_eq!(
			resource("https://aidash.example"),
			"https://aidash.example/mcp"
		);
		assert_eq!(
			resource_metadata("https://aidash.example"),
			"https://aidash.example/.well-known/oauth-protected-resource/mcp"
		);
	}
}
