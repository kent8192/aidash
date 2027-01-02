//! OAuth 2.1 authorization server and session management for external MCP clients (ADR 0297).
use super::*;
use crate::database::lock_order::{self, LockResource, SortedIds};
use crate::models::{Identities, McpClientSessions, McpProtocolSessions};
use aidash_application::tenants::{TenantDirectory, token_hash};
use aidash_domain::{
	Tenant, TenantKind,
	identity::{dashboard::session_revoked, mcp_clients},
	offering::Offering,
};
use aidash_integrations::{client_metadata, keyless};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use http::header::{ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL, CONTENT_TYPE, LOCATION};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::OnceLock;

#[cfg(test)]
mod tests;

const MAX_PENDING_REQUESTS: usize = 10_000;
const AUTHORIZATION_TTL_MINUTES: i64 = 10;

/// Active MCP client sign-in session returned to the account menu UI (ADR 0297).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AuthorizedMcpClient {
	pub id: Uuid,
	pub client_id: String,
	pub client_name: String,
	pub selected_tenant_ids: Vec<TenantId>,
	pub created_at: DateTime<Utc>,
	pub last_used_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateMcpClientRequest {
	selected_tenant_ids: Vec<TenantId>,
}

/// Dispatch OAuth discovery, authorization/consent, token/revocation, and `/api/mcp-clients` routes.
pub async fn handle(store: &Store, outside: &mut OutsideTx, req: &Request) -> Result<Reply> {
	let clients = metadata_clients()?;
	handle_with(store, outside, req, crate::store::offering(), clients).await
}

async fn handle_with(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	offering: Offering,
	clients: &keyless::Clients,
) -> Result<Reply> {
	match (req.method.as_str(), req.path.as_str()) {
		("GET", "/.well-known/oauth-authorization-server") => {
			authorization_server_metadata(store, offering)
		}
		(
			"GET",
			"/.well-known/oauth-protected-resource" | "/.well-known/oauth-protected-resource/mcp",
		) => protected_resource_metadata(store, offering),
		("GET", "/oauth/authorize") => authorize(store, outside, req, offering, clients).await,
		("GET", "/oauth/consent") => consent_page(store, outside, req, offering).await,
		("POST", "/oauth/consent") => consent_submit(store, outside, req, offering).await,
		("POST", "/oauth/token") => token_endpoint(store, outside, req, offering).await,
		("POST", "/oauth/revoke") => revoke_endpoint(store, outside, req, offering).await,
		("GET", "/api/mcp-clients") => list_clients(store, outside, req).await,
		("PATCH", path) if path.starts_with("/api/mcp-clients/") => {
			let id = parse_client_session_id(path)?;
			update_client(store, outside, req, id).await
		}
		("DELETE", path) if path.starts_with("/api/mcp-clients/") => {
			let id = parse_client_session_id(path)?;
			delete_client(store, outside, req, id).await
		}
		_ => Err(Error::NotFound("MCP OAuth route".into())),
	}
}

fn metadata_clients() -> Result<&'static keyless::Clients> {
	static CLIENTS: OnceLock<keyless::Clients> = OnceLock::new();
	if let Some(clients) = CLIENTS.get() {
		return Ok(clients);
	}
	let built = client_metadata::clients().map_err(|err| Error::Unavailable(err.to_string()))?;
	Ok(CLIENTS.get_or_init(|| built))
}

fn keyless_access(_store: &Store) -> Result<aidash_application::provider_access::KeylessAccess> {
	#[cfg(test)]
	if let Some(permitted) = &_store.keyless {
		return Ok(permitted.clone());
	}
	Ok(crate::worker::origins()?)
}

fn env_non_empty(name: &str) -> Option<String> {
	env::var(name)
		.ok()
		.map(|value| value.trim().to_owned())
		.filter(|value| !value.is_empty())
}

fn normalized_origin(origin: String) -> String {
	origin.trim_end_matches('/').to_owned()
}

fn require_authorization_server(store: &Store, offering: Offering) -> Result<String> {
	if offering == Offering::Cloud {
		return Err(Error::NotFound("OAuth authorization server".into()));
	}
	public_origin(store)?
		.map(normalized_origin)
		.ok_or_else(|| Error::NotFound("sign-in is not configured".into()))
}

fn cors_json(status: StatusCode, value: impl Serialize) -> Result<Reply> {
	let mut reply = Reply::json(value)?;
	reply.status = status;
	reply
		.headers
		.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
	reply
		.headers
		.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
	Ok(reply)
}

fn oauth_error(error: &str, description: &str) -> Result<Reply> {
	cors_json(
		StatusCode::BAD_REQUEST,
		json!({
			"error": error,
			"error_description": description,
		}),
	)
}

fn no_store(mut reply: Reply) -> Reply {
	reply
		.headers
		.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
	reply
}

fn redirect(destination: &str) -> Result<Reply> {
	let mut reply = Reply::empty(StatusCode::SEE_OTHER);
	reply.headers.insert(
		LOCATION,
		HeaderValue::from_str(destination)
			.map_err(|_| Error::Invalid("Invalid redirect location".into()))?,
	);
	Ok(no_store(reply))
}

fn random_token(prefix: &str) -> Result<SecretString> {
	let mut bytes = [0u8; 32];
	getrandom::fill(&mut bytes)
		.map_err(|_| Error::Internal("MCP OAuth credential generation failed".into()))?;
	Ok(format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes)).into())
}

fn lifetimes() -> Result<mcp_clients::Lifetimes> {
	lifetimes_from(
		env::var("AIDASH_MCP_ACCESS_SECONDS").ok().as_deref(),
		env::var("AIDASH_MCP_IDLE_SECONDS").ok().as_deref(),
		env::var("AIDASH_MCP_ABSOLUTE_SECONDS").ok().as_deref(),
	)
}

fn lifetimes_from(
	access: Option<&str>,
	idle: Option<&str>,
	absolute: Option<&str>,
) -> Result<mcp_clients::Lifetimes> {
	let defaults = mcp_clients::Lifetimes::default();
	let parse = |name: &str, raw: Option<&str>, default: i64| -> Result<i64> {
		match raw {
			Some(value) => value
				.trim()
				.parse::<i64>()
				.map_err(|_| Error::Invalid(format!("Invalid {name}"))),
			None => Ok(default),
		}
	};
	Ok(mcp_clients::Lifetimes::new(
		parse("AIDASH_MCP_ACCESS_SECONDS", access, defaults.access)?,
		parse("AIDASH_MCP_IDLE_SECONDS", idle, defaults.idle)?,
		parse("AIDASH_MCP_ABSOLUTE_SECONDS", absolute, defaults.absolute)?,
	)?)
}

fn valid_pkce_challenge(value: &str) -> bool {
	value.len() == 43
		&& URL_SAFE_NO_PAD
			.decode(value)
			.is_ok_and(|bytes| bytes.len() == 32)
}

fn valid_pkce_verifier(value: &str) -> bool {
	(43..=128).contains(&value.len())
		&& value
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

fn check_form_content_type(req: &Request) -> Result<()> {
	if let Some(content_type) = req.header("content-type") {
		let media_type = content_type
			.split(';')
			.next()
			.unwrap_or_default()
			.trim()
			.to_ascii_lowercase();
		if media_type != "application/x-www-form-urlencoded" {
			return Err(Error::Invalid(
				"Expected application/x-www-form-urlencoded body".into(),
			));
		}
	}
	Ok(())
}

fn parse_form_pairs(body: &[u8]) -> Result<Vec<(String, String)>> {
	if body.is_empty() {
		return Ok(Vec::new());
	}
	body.split(|&byte| byte == b'&')
		.filter(|pair| !pair.is_empty())
		.map(|pair| {
			let (key, value) = match pair.iter().position(|&byte| byte == b'=') {
				Some(index) => (&pair[..index], &pair[index + 1..]),
				None => (pair, &[][..]),
			};
			let decode = |raw: &[u8]| -> Result<String> {
				let spaces: Vec<u8> = raw
					.iter()
					.map(|&byte| if byte == b'+' { b' ' } else { byte })
					.collect();
				percent_encoding::percent_decode(&spaces)
					.decode_utf8()
					.map(std::borrow::Cow::into_owned)
					.map_err(|_| Error::Invalid("Invalid form encoding".into()))
			};
			Ok((decode(key)?, decode(value)?))
		})
		.collect()
}

fn parse_unique_form(body: &[u8]) -> Result<HashMap<String, String>> {
	let mut map = HashMap::new();
	for (key, value) in parse_form_pairs(body)? {
		if map.insert(key, value).is_some() {
			return Err(Error::Invalid("Duplicate form parameter".into()));
		}
	}
	Ok(map)
}

fn escape_html(value: &str) -> String {
	let mut out = String::with_capacity(value.len());
	for ch in value.chars() {
		match ch {
			'&' => out.push_str("&amp;"),
			'<' => out.push_str("&lt;"),
			'>' => out.push_str("&gt;"),
			'"' => out.push_str("&quot;"),
			'\'' => out.push_str("&#39;"),
			_ => out.push(ch),
		}
	}
	out
}

fn is_active_session(row: &McpClientSessions, now: DateTime<Utc>) -> bool {
	let last_seen = row.last_used_at.unwrap_or(row.created_at);
	let idle = Duration::try_seconds(row.idle_seconds).unwrap_or_else(|| Duration::days(30));
	row.consumed_at.is_some()
		&& row.revoked_at.is_none()
		&& row.expires_at > now
		&& now - last_seen < idle
}

fn parse_client_session_id(path: &str) -> Result<Uuid> {
	let tail = path
		.strip_prefix("/api/mcp-clients/")
		.filter(|rest| !rest.is_empty() && !rest.contains('/'))
		.ok_or_else(|| Error::NotFound("MCP client".into()))?;
	tail.parse::<Uuid>()
		.map_err(|_| Error::NotFound("MCP client".into()))
}

fn to_authorized_client(row: McpClientSessions) -> AuthorizedMcpClient {
	let selected_tenant_ids =
		serde_json::from_value::<Vec<TenantId>>(row.selected_tenants).unwrap_or_default();
	AuthorizedMcpClient {
		id: row.id,
		client_id: row.client_id,
		client_name: row.client_name,
		selected_tenant_ids,
		created_at: row.created_at,
		last_used_at: row.last_used_at,
	}
}

async fn revoke_session_locked(
	tx: &mut AtomicTransaction,
	row: &mut McpClientSessions,
	now: DateTime<Utc>,
) -> Result<()> {
	row.revoked_at.get_or_insert(now);
	row.put(tx).await?;
	McpProtocolSessions::objects()
		.filter(McpProtocolSessions::field_client_session_id().eq(row.id))
		.delete_with_conn(tx)
		.await?;
	Ok(())
}

fn validate_selected_tenants(
	visible: &[(Tenant, aidash_domain::TenantMembership)],
	selected: &BTreeSet<TenantId>,
) -> Result<Vec<TenantId>> {
	if selected.is_empty() {
		return Err(Error::Unprocessable("Select at least one Tenant".into()));
	}
	let by_id: BTreeMap<TenantId, &Tenant> = visible
		.iter()
		.map(|(tenant, _)| (tenant.id, tenant))
		.collect();
	for tenant_id in selected {
		let Some(tenant) = by_id.get(tenant_id) else {
			return Err(Error::Unprocessable(
				"Selected Tenant is not accessible".into(),
			));
		};
		if tenant.kind != TenantKind::Personal && !tenant.mcp_clients_enabled {
			return Err(Error::Unprocessable(
				"MCP clients are disabled for a selected Shared Tenant".into(),
			));
		}
	}
	Ok(selected.iter().copied().collect())
}

fn authorization_server_metadata(store: &Store, offering: Offering) -> Result<Reply> {
	let origin = require_authorization_server(store, offering)?;
	cors_json(
		StatusCode::OK,
		json!({
			"issuer": origin,
			"authorization_endpoint": format!("{origin}/oauth/authorize"),
			"token_endpoint": format!("{origin}/oauth/token"),
			"revocation_endpoint": format!("{origin}/oauth/revoke"),
			"response_types_supported": ["code"],
			"response_modes_supported": ["query"],
			"grant_types_supported": ["authorization_code", "refresh_token"],
			"code_challenge_methods_supported": ["S256"],
			"token_endpoint_auth_methods_supported": ["none"],
			"revocation_endpoint_auth_methods_supported": ["none"],
			"client_id_metadata_document_supported": true,
		}),
	)
}

fn protected_resource_metadata(store: &Store, offering: Offering) -> Result<Reply> {
	protected_resource_metadata_with_env(
		store,
		offering,
		env_non_empty("AIDASH_OIDC_PUBLIC_ORIGIN"),
		env_non_empty("AIDASH_COMMON_AUTH_ISSUER").or_else(|| env_non_empty("AIDASH_OIDC_ISSUER")),
	)
}

fn protected_resource_metadata_with_env(
	store: &Store,
	offering: Offering,
	cloud_public_origin: Option<String>,
	cloud_auth_issuer: Option<String>,
) -> Result<Reply> {
	let (origin, auth_issuer) = if offering == Offering::Cloud {
		let origin = public_origin(store)?
			.or(cloud_public_origin)
			.map(normalized_origin)
			.ok_or_else(|| Error::NotFound("sign-in is not configured".into()))?;
		let issuer = cloud_auth_issuer
			.map(normalized_origin)
			.ok_or_else(|| Error::NotFound("authorization server is not configured".into()))?;
		(origin, issuer)
	} else {
		let origin = public_origin(store)?
			.map(normalized_origin)
			.ok_or_else(|| Error::NotFound("sign-in is not configured".into()))?;
		(origin.clone(), origin)
	};
	cors_json(
		StatusCode::OK,
		json!({
			"resource": format!("{origin}/mcp"),
			"authorization_servers": [auth_issuer],
			"bearer_methods_supported": ["header"],
		}),
	)
}

async fn authorize(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	offering: Offering,
	clients: &keyless::Clients,
) -> Result<Reply> {
	let origin = require_authorization_server(store, offering)?;
	let lifetimes = lifetimes()?;
	if req.query.get("response_type").map(String::as_str) != Some("code") {
		return Err(Error::Invalid("response_type must be code".into()));
	}
	if req.query.get("code_challenge_method").map(String::as_str) != Some("S256") {
		return Err(Error::Invalid("code_challenge_method must be S256".into()));
	}
	let client_id = req
		.query
		.get("client_id")
		.filter(|value| !value.is_empty())
		.ok_or_else(|| Error::Invalid("missing client_id".into()))?;
	let redirect_uri = req
		.query
		.get("redirect_uri")
		.filter(|value| !value.is_empty())
		.ok_or_else(|| Error::Invalid("missing redirect_uri".into()))?;
	let code_challenge = req
		.query
		.get("code_challenge")
		.filter(|value| valid_pkce_challenge(value))
		.ok_or_else(|| {
			Error::Invalid("code_challenge must be a 43-character base64url S256 digest".into())
		})?;
	let state = req.query.get("state").cloned();
	if state
		.as_ref()
		.is_some_and(|value| value.len() > mcp_clients::MAX_STATE)
	{
		return Err(Error::Invalid("state exceeds maximum length".into()));
	}
	let expected_resource = format!("{origin}/mcp");
	if let Some(resource) = req.query.get("resource")
		&& resource != &expected_resource
	{
		return Err(Error::Invalid(
			"resource does not match this Deployment's /mcp endpoint".into(),
		));
	}

	mcp_clients::client_id(client_id)?;
	mcp_clients::redirect_uri(redirect_uri)?;

	let keyless = keyless_access(store)?;
	let destination = keyless.destination(client_id)?;
	let body = outside
		.exclusive(async || client_metadata::fetch(clients, destination, client_id).await)
		.await?;
	let metadata = mcp_clients::metadata(client_id, &body)?;
	if !mcp_clients::redirect_registered(&metadata.redirect_uris, redirect_uri) {
		return Err(Error::Invalid(
			"redirect_uri is not registered in the client metadata document".into(),
		));
	}

	let request_id = Uuid::new_v4();
	let now = Utc::now();
	let row = McpClientSessions {
		id: request_id,
		client_id: metadata.client_id,
		client_name: metadata.client_name,
		redirect_uri: redirect_uri.clone(),
		state,
		code_challenge: code_challenge.clone(),
		origin,
		browser_exchange_id: None,
		code_hash: None,
		consumed_at: None,
		identity_id: None,
		issuer: None,
		auth_time: None,
		provider_session: None,
		selected_tenants: json!([]),
		access_token_hash: None,
		access_expires_at: None,
		refresh_token_hash: None,
		previous_refresh_hash: None,
		successor_issued_at: None,
		successor_used_at: None,
		idle_seconds: lifetimes.idle,
		created_at: now,
		expires_at: now + Duration::minutes(AUTHORIZATION_TTL_MINUTES),
		last_used_at: None,
		revoked_at: None,
	};

	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			exchanges::serialize(tx, LockResource::McpClientSessions, "mcp-oauth/v1".into())
				.await?;
			McpClientSessions::objects()
				.filter(McpClientSessions::field_consumed_at().is_null())
				.filter(McpClientSessions::field_expires_at().lte(now))
				.delete_with_conn(tx)
				.await?;
			if McpClientSessions::objects()
				.filter(McpClientSessions::field_consumed_at().is_null())
				.count_with_db(tx)
				.await? >= MAX_PENDING_REQUESTS
			{
				return Err(Error::Unavailable("Too many pending sign-ins".into()));
			}
			row.add(tx).await
		})
		.await?;

	redirect(&format!("/oauth/consent?request={request_id}"))
}

fn pending_row_valid(row: &McpClientSessions, origin: &str, now: DateTime<Utc>) -> bool {
	row.origin == origin
		&& row.consumed_at.is_none()
		&& row.revoked_at.is_none()
		&& row.code_hash.is_none()
		&& row.expires_at > now
}

fn render_consent_html(
	row: &McpClientSessions,
	csrf: &SecretString,
	tenants: &[Tenant],
) -> Result<Reply> {
	let redirect_url = Url::parse(&row.redirect_uri).map_err(|_| Error::Unauthorized)?;
	let redirect_origin = redirect_url.origin().ascii_serialization();
	let csp = format!(
		"default-src 'none'; style-src 'unsafe-inline'; form-action 'self' {redirect_origin}; frame-ancestors 'none'; base-uri 'none'"
	);
	let client_name = escape_html(&row.client_name);
	let client_id = escape_html(&row.client_id);
	let csrf_escaped = escape_html(csrf.expose_secret());
	let mut tenant_items = String::new();
	for tenant in tenants {
		let label = escape_html(&tenant.label);
		let kind_badge = if tenant.kind == TenantKind::Personal {
			"Personal"
		} else {
			"Shared"
		};
		let disabled = tenant.kind != TenantKind::Personal && !tenant.mcp_clients_enabled;
		let attrs = if tenant.kind == TenantKind::Personal {
			" checked"
		} else if disabled {
			" disabled"
		} else {
			""
		};
		let note = if disabled {
			r#" <span class="disabled-note">(MCP clients disabled by a Tenant administrator)</span>"#
		} else {
			""
		};
		tenant_items.push_str(&format!(
			r#"<label class="tenant-row"><input type="checkbox" name="tenant_id" value="{id}"{attrs}><span><strong>{label}</strong> <span class="kind">{kind_badge}</span>{note}</span></label>"#,
			id = tenant.id,
		));
	}
	let html = format!(
		r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="referrer" content="same-origin"><title>Authorize {client_name}</title><style>body{{font-family:system-ui,-apple-system,sans-serif;max-width:34rem;margin:3rem auto;padding:0 1.25rem;color:#111827;line-height:1.5}}h1{{font-size:1.35rem;margin:0 0 .5rem}}code{{font-size:.85rem;word-break:break-all;background:#f3f4f6;padding:.15rem .35rem;border-radius:.25rem}}.tenants{{display:flex;flex-direction:column;gap:.5rem;margin:1rem 0 1.5rem;padding:1rem;border:1px solid #e5e7eb;border-radius:.5rem}}.tenant-row{{display:flex;align-items:flex-start;gap:.6rem}}.kind{{font-size:.8rem;color:#4b5563}}.disabled-note{{font-size:.85rem;color:#991b1b}}.actions{{display:flex;gap:.75rem}}button{{padding:.55rem 1rem;border-radius:.375rem;border:1px solid #d1d5db;cursor:pointer;font-size:.95rem}}button[value="allow"]{{background:#111827;color:#fff;border-color:#111827}}</style></head><body><h1>Authorize {client_name}</h1><p>Client ID: <code>{client_id}</code></p><p>Select the Tenants this MCP client session may access in your name. You can change or revoke this grant later from the account menu.</p><form action="/oauth/consent" method="post"><input type="hidden" name="request" value="{request_id}"><input type="hidden" name="csrf" value="{csrf_escaped}"><div class="tenants">{tenant_items}</div><div class="actions"><button type="submit" name="decision" value="allow">Allow</button><button type="submit" name="decision" value="deny">Deny</button></div></form></body></html>"#,
		request_id = row.id,
	);
	let mut reply = Reply::empty(StatusCode::OK);
	reply.headers.insert(
		CONTENT_TYPE,
		HeaderValue::from_static("text/html; charset=utf-8"),
	);
	reply.headers.insert(
		"content-security-policy",
		HeaderValue::from_str(&csp).map_err(|_| Error::Unauthorized)?,
	);
	reply.body = html.into();
	Ok(no_store(reply))
}

async fn consent_page(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	offering: Offering,
) -> Result<Reply> {
	let origin = require_authorization_server(store, offering)?;
	let id: Uuid = req
		.query
		.get("request")
		.and_then(|value| value.parse().ok())
		.ok_or(Error::Unauthorized)?;
	let initial = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			McpClientSessions::objects()
				.filter(McpClientSessions::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)
		})
		.await?;
	if !pending_row_valid(&initial, &origin, Utc::now()) {
		return Err(Error::Unauthorized);
	}
	let session = match browser_session(store, outside, req, None).await {
		Ok(session) => session,
		Err(Error::Unauthorized) if initial.browser_exchange_id.is_none() => {
			return begin_browser_login(store, outside, &format!("/oauth/consent?request={id}"))
				.await
				.map(no_store);
		}
		Err(err) => return Err(err),
	};
	let row = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::McpClientSessions, lock_order::Update>(
				tx,
				SortedIds::new([id]),
			)
			.await?;
			let mut row = McpClientSessions::objects()
				.filter(McpClientSessions::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			if !pending_row_valid(&row, &origin, Utc::now()) {
				return Err(Error::Unauthorized);
			}
			if let Some(bound) = row.browser_exchange_id
				&& bound != session.exchange_id
			{
				return Err(Error::Unauthorized);
			}
			if row.browser_exchange_id.is_none() {
				row.browser_exchange_id = Some(session.exchange_id);
				row.put(tx).await?;
			}
			Ok(row)
		})
		.await?;
	let mut tenants: Vec<Tenant> = store
		.identity_tenants(outside, session.identity_id)
		.await?
		.into_iter()
		.map(|(tenant, _)| tenant)
		.collect();
	tenants.sort_by(|left, right| {
		(
			left.kind != TenantKind::Personal,
			left.label.to_lowercase(),
			left.id,
		)
			.cmp(&(
				right.kind != TenantKind::Personal,
				right.label.to_lowercase(),
				right.id,
			))
	});
	render_consent_html(&row, &session.csrf_token, &tenants)
}

async fn consent_submit(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	offering: Offering,
) -> Result<Reply> {
	let origin = require_authorization_server(store, offering)?;
	check_form_content_type(req)?;
	let pairs = parse_form_pairs(&req.body)?;
	let mut request_raw: Option<String> = None;
	let mut csrf_raw: Option<String> = None;
	let mut decision_raw: Option<String> = None;
	let mut selected_tenants = BTreeSet::new();
	for (key, value) in pairs {
		match key.as_str() {
			"request" => request_raw = Some(value),
			"csrf" => csrf_raw = Some(value),
			"decision" => decision_raw = Some(value),
			"tenant_id" => {
				let tenant_id = value
					.parse::<TenantId>()
					.map_err(|_| Error::Unprocessable("Invalid Tenant selection".into()))?;
				selected_tenants.insert(tenant_id);
			}
			_ => {}
		}
	}
	let id: Uuid = request_raw
		.as_deref()
		.and_then(|value| value.parse().ok())
		.ok_or(Error::Unauthorized)?;
	let csrf = csrf_raw.ok_or(Error::Unauthorized)?;
	let decision = decision_raw
		.as_deref()
		.ok_or_else(|| Error::Invalid("decision must be allow or deny".into()))?;
	if !matches!(decision, "allow" | "deny") {
		return Err(Error::Invalid("decision must be allow or deny".into()));
	}
	let session = browser_session(store, outside, req, Some(&csrf)).await?;

	let initial = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			McpClientSessions::objects()
				.filter(McpClientSessions::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)
		})
		.await?;
	if !pending_row_valid(&initial, &origin, Utc::now())
		|| initial.browser_exchange_id != Some(session.exchange_id)
	{
		return Err(Error::Unauthorized);
	}

	if decision == "deny" {
		let denied = store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				lock_order::lock_rows::<lock_order::McpClientSessions, lock_order::Update>(
					tx,
					SortedIds::new([id]),
				)
				.await?;
				let mut row = McpClientSessions::objects()
					.filter(McpClientSessions::field_id().eq(id))
					.all_with_executor(tx)
					.await?
					.pop()
					.ok_or(Error::Unauthorized)?;
				let now = Utc::now();
				if !pending_row_valid(&row, &origin, now)
					|| row.browser_exchange_id != Some(session.exchange_id)
				{
					return Err(Error::Unauthorized);
				}
				row.revoked_at = Some(now);
				row.consumed_at = Some(now);
				row.put(tx).await?;
				Ok(row)
			})
			.await?;
		let mut callback = Url::parse(&denied.redirect_uri).map_err(|_| Error::Unauthorized)?;
		{
			let mut pairs = callback.query_pairs_mut();
			pairs.append_pair("error", "access_denied");
			pairs.append_pair("iss", &origin);
			if let Some(state) = &denied.state {
				pairs.append_pair("state", state);
			}
		}
		return redirect(callback.as_str());
	}

	let visible = store.identity_tenants(outside, session.identity_id).await?;
	let selected_list = validate_selected_tenants(&visible, &selected_tenants)?;
	let code = random_token("")?;
	let code_hash = token_hash(&code);
	let approved = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::McpClientSessions, lock_order::Update>(
				tx,
				SortedIds::new([id]),
			)
			.await?;
			let mut row = McpClientSessions::objects()
				.filter(McpClientSessions::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let now = Utc::now();
			if !pending_row_valid(&row, &origin, now)
				|| row.browser_exchange_id != Some(session.exchange_id)
			{
				return Err(Error::Unauthorized);
			}
			row.code_hash = Some(code_hash.to_vec());
			row.identity_id = Some(session.identity_id.get());
			row.issuer = Some(session.issuer);
			row.auth_time = Some(session.auth_time);
			row.provider_session = session.provider_session;
			row.selected_tenants = json!(selected_list);
			row.expires_at = now + Duration::minutes(AUTHORIZATION_TTL_MINUTES);
			row.put(tx).await?;
			Ok(row)
		})
		.await?;
	let mut callback = Url::parse(&approved.redirect_uri).map_err(|_| Error::Unauthorized)?;
	{
		let mut pairs = callback.query_pairs_mut();
		pairs.append_pair("code", code.expose_secret());
		pairs.append_pair("iss", &origin);
		if let Some(state) = &approved.state {
			pairs.append_pair("state", state);
		}
	}
	redirect(callback.as_str())
}

async fn token_endpoint(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	offering: Offering,
) -> Result<Reply> {
	let origin = require_authorization_server(store, offering)?;
	let lifetimes = lifetimes()?;
	if check_form_content_type(req).is_err() {
		return oauth_error(
			"invalid_request",
			"token endpoint expects application/x-www-form-urlencoded",
		);
	}
	let Ok(form) = parse_unique_form(&req.body) else {
		return oauth_error("invalid_request", "invalid form body");
	};
	let Some(grant_type) = form.get("grant_type").map(String::as_str) else {
		return oauth_error("invalid_request", "missing grant_type");
	};
	match grant_type {
		"authorization_code" => {
			exchange_authorization_code(store, outside, &origin, lifetimes, &form).await
		}
		"refresh_token" => exchange_refresh_token(store, outside, &origin, lifetimes, &form).await,
		_ => oauth_error(
			"unsupported_grant_type",
			"grant_type must be authorization_code or refresh_token",
		),
	}
}

async fn exchange_authorization_code(
	store: &Store,
	outside: &mut OutsideTx,
	origin: &str,
	lifetimes: mcp_clients::Lifetimes,
	form: &HashMap<String, String>,
) -> Result<Reply> {
	let Some(code) = form.get("code").filter(|value| !value.is_empty()) else {
		return oauth_error("invalid_request", "missing code");
	};
	let Some(client_id) = form.get("client_id").filter(|value| !value.is_empty()) else {
		return oauth_error("invalid_request", "missing client_id");
	};
	let Some(redirect_uri) = form.get("redirect_uri").filter(|value| !value.is_empty()) else {
		return oauth_error("invalid_request", "missing redirect_uri");
	};
	let Some(code_verifier) = form.get("code_verifier").filter(|value| !value.is_empty()) else {
		return oauth_error("invalid_request", "missing code_verifier");
	};
	let expected_resource = format!("{origin}/mcp");
	if let Some(resource) = form.get("resource")
		&& resource != &expected_resource
	{
		return oauth_error(
			"invalid_target",
			"resource does not match this Deployment's /mcp endpoint",
		);
	}
	if !valid_pkce_verifier(code_verifier) {
		return oauth_error("invalid_grant", "invalid code_verifier");
	}
	let code_hash = token_hash(&SecretString::from(code.clone()));
	let expected_challenge =
		app::provider_authorization::challenge(&SecretString::from(code_verifier.clone()));

	let candidate = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let Some(found) = McpClientSessions::objects()
				.filter(McpClientSessions::field_code_hash().eq(Some(code_hash.to_vec())))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(None);
			};
			Ok(found.identity_id.map(|person_id| (found.id, person_id)))
		})
		.await?;
	let Some((session_id, person_id)) = candidate else {
		return oauth_error("invalid_grant", "invalid authorization code");
	};
	if let Err(err) = check_identity_status(store, outside, person_id.into()).await {
		return match err {
			Error::Unauthorized => oauth_error("invalid_grant", "identity is no longer valid"),
			other => Err(other),
		};
	}

	let access_token = random_token(mcp_clients::ACCESS_PREFIX)?;
	let refresh_token = random_token(mcp_clients::REFRESH_PREFIX)?;
	let access_hash = token_hash(&access_token);
	let refresh_hash = token_hash(&refresh_token);

	let issued = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::Identities, lock_order::Share>(
				tx,
				SortedIds::new([person_id]),
			)
			.await?;
			let Some(person) = Identities::objects()
				.filter(Identities::field_id().eq(person_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(None);
			};
			lock_order::lock_rows::<lock_order::McpClientSessions, lock_order::Update>(
				tx,
				SortedIds::new([session_id]),
			)
			.await?;
			let Some(mut row) = McpClientSessions::objects()
				.filter(McpClientSessions::field_id().eq(session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(None);
			};
			let now = Utc::now();
			let Some(auth_time) = row.auth_time else {
				return Ok(None);
			};
			if person.disabled_at.is_some()
				|| row.identity_id != Some(person.id)
				|| row.issuer.as_deref() != Some(person.issuer.as_str())
				|| session_revoked(auth_time, person.valid_since)
				|| row.origin != origin
				|| row.client_id != *client_id
				|| row.redirect_uri != *redirect_uri
				|| !app::egress::credentials_match(&row.code_challenge, &expected_challenge)
				|| row.code_hash.as_deref() != Some(code_hash.as_slice())
				|| row.consumed_at.is_some()
				|| row.revoked_at.is_some()
				|| row.expires_at <= now
			{
				return Ok(None);
			}
			let absolute_end = now + Duration::seconds(lifetimes.absolute);
			let access_end = (now + Duration::seconds(lifetimes.access)).min(absolute_end);
			let expires_in = (access_end - now).num_seconds().max(1);
			row.consumed_at = Some(now);
			row.code_hash = None;
			row.access_token_hash = Some(access_hash.to_vec());
			row.access_expires_at = Some(access_end);
			row.refresh_token_hash = Some(refresh_hash.to_vec());
			row.previous_refresh_hash = None;
			row.successor_issued_at = None;
			row.successor_used_at = None;
			row.idle_seconds = lifetimes.idle;
			row.last_used_at = Some(now);
			row.expires_at = absolute_end;
			row.put(tx).await?;
			Ok(Some(expires_in))
		})
		.await?;
	let Some(expires_in) = issued else {
		return oauth_error(
			"invalid_grant",
			"authorization code is invalid, expired, or already used",
		);
	};
	cors_json(
		StatusCode::OK,
		json!({
			"access_token": access_token.expose_secret(),
			"token_type": "Bearer",
			"expires_in": expires_in,
			"refresh_token": refresh_token.expose_secret(),
		}),
	)
}

async fn exchange_refresh_token(
	store: &Store,
	outside: &mut OutsideTx,
	origin: &str,
	lifetimes: mcp_clients::Lifetimes,
	form: &HashMap<String, String>,
) -> Result<Reply> {
	let Some(presented) = form
		.get("refresh_token")
		.filter(|value| value.starts_with(mcp_clients::REFRESH_PREFIX))
	else {
		return oauth_error("invalid_grant", "invalid refresh_token");
	};
	let expected_resource = format!("{origin}/mcp");
	if let Some(resource) = form.get("resource")
		&& resource != &expected_resource
	{
		return oauth_error(
			"invalid_target",
			"resource does not match this Deployment's /mcp endpoint",
		);
	}
	let presented_client_id = form.get("client_id").map(String::as_str);
	let presented_hash = token_hash(&SecretString::from(presented.clone()));

	let candidate = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let found = McpClientSessions::objects()
				.filter(
					McpClientSessions::field_refresh_token_hash().eq(Some(presented_hash.to_vec())),
				)
				.all_with_executor(tx)
				.await?
				.pop();
			let found = match found {
				Some(row) => Some(row),
				None => McpClientSessions::objects()
					.filter(
						McpClientSessions::field_previous_refresh_hash()
							.eq(Some(presented_hash.to_vec())),
					)
					.all_with_executor(tx)
					.await?
					.pop(),
			};
			Ok(found.and_then(|row| row.identity_id.map(|person_id| (row.id, person_id))))
		})
		.await?;
	let Some((session_id, person_id)) = candidate else {
		return oauth_error("invalid_grant", "invalid refresh_token");
	};
	if let Err(err) = check_identity_status(store, outside, person_id.into()).await {
		return match err {
			Error::Unauthorized => oauth_error("invalid_grant", "identity is no longer valid"),
			other => Err(other),
		};
	}

	let new_access = random_token(mcp_clients::ACCESS_PREFIX)?;
	let new_refresh = random_token(mcp_clients::REFRESH_PREFIX)?;
	let new_access_hash = token_hash(&new_access);
	let new_refresh_hash = token_hash(&new_refresh);

	let rotated = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::Identities, lock_order::Share>(
				tx,
				SortedIds::new([person_id]),
			)
			.await?;
			let Some(person) = Identities::objects()
				.filter(Identities::field_id().eq(person_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(None);
			};
			lock_order::lock_rows::<lock_order::McpClientSessions, lock_order::Update>(
				tx,
				SortedIds::new([session_id]),
			)
			.await?;
			let Some(mut row) = McpClientSessions::objects()
				.filter(McpClientSessions::field_id().eq(session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(None);
			};
			let now = Utc::now();
			let Some(auth_time) = row.auth_time else {
				return Ok(None);
			};
			let last_seen = row.last_used_at.unwrap_or(row.created_at);
			let idle =
				Duration::try_seconds(row.idle_seconds).unwrap_or_else(|| Duration::days(30));
			if person.disabled_at.is_some()
				|| row.identity_id != Some(person.id)
				|| row.issuer.as_deref() != Some(person.issuer.as_str())
				|| session_revoked(auth_time, person.valid_since)
				|| row.origin != origin
				|| presented_client_id.is_some_and(|cid| cid != row.client_id)
				|| row.revoked_at.is_some()
				|| row.consumed_at.is_none()
				|| row.expires_at <= now
				|| now - last_seen >= idle
			{
				return Ok(None);
			}
			let is_current = row.refresh_token_hash.as_deref() == Some(presented_hash.as_slice());
			let is_previous =
				row.previous_refresh_hash.as_deref() == Some(presented_hash.as_slice());
			if !is_current && !is_previous {
				return Ok(None);
			}
			let successor = if is_current {
				None
			} else {
				let state = if row.successor_used_at.is_some() {
					mcp_clients::SuccessorState::Used
				} else if row.successor_issued_at.is_some_and(|issued| {
					now - issued <= Duration::seconds(mcp_clients::RECOVERY_SECONDS)
				}) {
					mcp_clients::SuccessorState::Unused
				} else {
					mcp_clients::SuccessorState::Stale
				};
				Some(state)
			};
			match mcp_clients::refresh(successor) {
				mcp_clients::Refresh::Issue => {
					let access_end =
						(now + Duration::seconds(lifetimes.access)).min(row.expires_at);
					let expires_in = (access_end - now).num_seconds().max(1);
					row.previous_refresh_hash = row.refresh_token_hash.take();
					row.refresh_token_hash = Some(new_refresh_hash.to_vec());
					row.successor_issued_at = Some(now);
					row.successor_used_at = None;
					row.access_token_hash = Some(new_access_hash.to_vec());
					row.access_expires_at = Some(access_end);
					row.last_used_at = Some(last_seen.max(now));
					row.put(tx).await?;
					Ok(Some(expires_in))
				}
				mcp_clients::Refresh::Recover => {
					let access_end =
						(now + Duration::seconds(lifetimes.access)).min(row.expires_at);
					let expires_in = (access_end - now).num_seconds().max(1);
					row.refresh_token_hash = Some(new_refresh_hash.to_vec());
					row.access_token_hash = Some(new_access_hash.to_vec());
					row.access_expires_at = Some(access_end);
					row.last_used_at = Some(last_seen.max(now));
					row.put(tx).await?;
					Ok(Some(expires_in))
				}
				mcp_clients::Refresh::Revoke => {
					revoke_session_locked(tx, &mut row, now).await?;
					Ok(None)
				}
			}
		})
		.await?;
	let Some(expires_in) = rotated else {
		return oauth_error(
			"invalid_grant",
			"refresh token is invalid, expired, or revoked",
		);
	};
	cors_json(
		StatusCode::OK,
		json!({
			"access_token": new_access.expose_secret(),
			"token_type": "Bearer",
			"expires_in": expires_in,
			"refresh_token": new_refresh.expose_secret(),
		}),
	)
}

async fn revoke_endpoint(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	offering: Offering,
) -> Result<Reply> {
	let origin = require_authorization_server(store, offering)?;
	check_form_content_type(req)?;
	let form = parse_unique_form(&req.body)?;
	if let Some(token) = form.get("token").filter(|value| !value.is_empty()) {
		let hash = token_hash(&SecretString::from(token.clone()));
		store
			.pool
			.atomic_with(outside, &Global, async |tx| {
				let candidate = McpClientSessions::objects()
					.filter(McpClientSessions::field_access_token_hash().eq(Some(hash.to_vec())))
					.all_with_executor(tx)
					.await?
					.pop();
				let candidate = match candidate {
					Some(row) => Some(row),
					None => McpClientSessions::objects()
						.filter(
							McpClientSessions::field_refresh_token_hash().eq(Some(hash.to_vec())),
						)
						.all_with_executor(tx)
						.await?
						.pop(),
				};
				let candidate = match candidate {
					Some(row) => Some(row),
					None => McpClientSessions::objects()
						.filter(
							McpClientSessions::field_previous_refresh_hash()
								.eq(Some(hash.to_vec())),
						)
						.all_with_executor(tx)
						.await?
						.pop(),
				};
				if let Some(found) = candidate
					&& found.origin == origin
				{
					lock_order::lock_rows::<lock_order::McpClientSessions, lock_order::Update>(
						tx,
						SortedIds::new([found.id]),
					)
					.await?;
					if let Some(mut row) = McpClientSessions::objects()
						.filter(McpClientSessions::field_id().eq(found.id))
						.all_with_executor(tx)
						.await?
						.pop() && row.origin == origin
						&& (row.access_token_hash.as_deref() == Some(hash.as_slice())
							|| row.refresh_token_hash.as_deref() == Some(hash.as_slice())
							|| row.previous_refresh_hash.as_deref() == Some(hash.as_slice()))
					{
						revoke_session_locked(tx, &mut row, Utc::now()).await?;
					}
				}
				Ok(())
			})
			.await?;
	}
	let mut reply = Reply::empty(StatusCode::OK);
	reply
		.headers
		.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
	Ok(no_store(reply))
}

async fn list_clients(store: &Store, outside: &mut OutsideTx, req: &Request) -> Result<Reply> {
	let session = browser_session(store, outside, req, None).await?;
	let clients = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let person = Identities::objects()
				.filter(Identities::field_id().eq(session.identity_id.get()))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			let now = Utc::now();
			let mut active: Vec<McpClientSessions> = McpClientSessions::objects()
				.filter(McpClientSessions::field_identity_id().eq(Some(session.identity_id.get())))
				.all_with_executor(tx)
				.await?
				.into_iter()
				.filter(|row| {
					is_active_session(row, now)
						&& row
							.auth_time
							.is_some_and(|at| !session_revoked(at, person.valid_since))
				})
				.collect();
			active
				.sort_by_key(|row| (std::cmp::Reverse(row.created_at), std::cmp::Reverse(row.id)));
			Ok(active
				.into_iter()
				.map(to_authorized_client)
				.collect::<Vec<_>>())
		})
		.await?;
	Ok(no_store(Reply::json(clients)?))
}

async fn update_client(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	id: Uuid,
) -> Result<Reply> {
	let session = browser_session(store, outside, req, None).await?;
	let body: UpdateMcpClientRequest = serde_json::from_slice(&req.body)?;
	let selected_set: BTreeSet<TenantId> = body.selected_tenant_ids.into_iter().collect();
	if selected_set.is_empty() {
		return Err(Error::Unprocessable("Select at least one Tenant".into()));
	}
	let visible = store.identity_tenants(outside, session.identity_id).await?;
	let selected_list = validate_selected_tenants(&visible, &selected_set)?;

	let updated = store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::Identities, lock_order::Share>(
				tx,
				SortedIds::new([session.identity_id.get()]),
			)
			.await?;
			let person = Identities::objects()
				.filter(Identities::field_id().eq(session.identity_id.get()))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or(Error::Unauthorized)?;
			lock_order::lock_rows::<lock_order::McpClientSessions, lock_order::Update>(
				tx,
				SortedIds::new([id]),
			)
			.await?;
			let mut row = McpClientSessions::objects()
				.filter(McpClientSessions::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or_else(|| Error::NotFound("MCP client".into()))?;
			let now = Utc::now();
			if row.identity_id != Some(session.identity_id.get())
				|| !is_active_session(&row, now)
				|| row
					.auth_time
					.is_none_or(|at| session_revoked(at, person.valid_since))
			{
				return Err(Error::NotFound("MCP client".into()));
			}
			row.selected_tenants = json!(selected_list);
			row.put(tx).await?;
			Ok(to_authorized_client(row))
		})
		.await?;
	Ok(no_store(Reply::json(updated)?))
}

async fn delete_client(
	store: &Store,
	outside: &mut OutsideTx,
	req: &Request,
	id: Uuid,
) -> Result<Reply> {
	let session = browser_session(store, outside, req, None).await?;
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::McpClientSessions, lock_order::Update>(
				tx,
				SortedIds::new([id]),
			)
			.await?;
			let mut row = McpClientSessions::objects()
				.filter(McpClientSessions::field_id().eq(id))
				.all_with_executor(tx)
				.await?
				.pop()
				.ok_or_else(|| Error::NotFound("MCP client".into()))?;
			if row.identity_id != Some(session.identity_id.get()) {
				return Err(Error::NotFound("MCP client".into()));
			}
			revoke_session_locked(tx, &mut row, Utc::now()).await
		})
		.await?;
	Ok(no_store(Reply::empty(StatusCode::NO_CONTENT)))
}
