//! A Tenant's MCP OAuth grants (ADRs 0100 and 0289). Tokens never enter metadata responses.
use crate::{
	Error, Result,
	plan_connections::RefreshFailure,
	ports::oauth::*,
	provider_access::KeyMaterialReader,
	provider_authorization::{challenge, random_secret},
	provider_credentials::{ClientBinding, Store},
	workspace_secrets::{SecretCall, SecretRoute},
};
use aidash_capability::connection::ClientSecretRef;
use aidash_domain::oauth_connections::{
	self as domain, ClientRef, ConnectionState, OAuthConnection,
};
use aidash_domain::{
	TenantAccess, TenantId,
	ids::{ConnectionId, IdentityId},
	rotation::Recovery,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use url::Url;
use uuid::Uuid;

pub const LIFETIME_MINUTES: i64 = 15;
#[derive(Clone)]
pub struct ExchangeGrant {
	pub configured: bool,
	pub issuer: String,
	pub resource: String,
	pub client_id: String,
	pub client: Option<ClientSecretRef>,
	pub redirect_uri: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
	pub version: String,
	pub expires_in: Option<u64>,
	pub scope: Option<String>,
	#[serde(default)]
	pub refresh: bool,
}
#[async_trait]
pub trait ConnectionCalls: Send + Sync {
	async fn exchange(
		&self,
		tenant_id: TenantId,
		connection: ConnectionId,
		grant: ExchangeGrant,
		code: &str,
		verifier: &SecretString,
	) -> Result<Receipt>;
	async fn refresh(
		&self,
		tenant_id: TenantId,
		connection: ConnectionId,
		version: &str,
	) -> std::result::Result<Receipt, RefreshFailure>;
	async fn revoke(
		&self,
		tenant_id: TenantId,
		connection: ConnectionId,
		version: &str,
	) -> Result<()>;
	async fn route(
		&self,
		tenant_id: TenantId,
		connection: ConnectionId,
		version: &str,
		call: SecretCall,
	) -> Result<SecretRoute>;
}

/// Bounds from the enabled Tenant Plugin's MCP tool, supplied by its adapter.
pub struct ToolGrant {
	pub endpoint: String,
	pub scopes: Vec<String>,
}
/// Private pending state. The server adds its browser/session binding before reserving it.
#[derive(Serialize, Deserialize)]
pub struct Pending {
	pub tenant_id: TenantId,
	pub connected_by: IdentityId,
	pub resource: String,
	pub issuer: String,
	pub client: ClientRef,
	pub scopes: Vec<String>,
	pub pkce_verifier: String,
	pub redirect_uri: String,
	pub return_to: String,
	/// A disconnected/replaced connection must never be resurrected by its old callback.
	pub connection: ConnectionId,
	pub revision: i64,
}
pub struct Begin {
	pub authorization_url: String,
	pub state: SecretString,
	pub pending: Pending,
}
#[derive(Debug, Clone, Copy, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ConnectionAuthorizationOutcome")]
pub enum Outcome {
	Connected,
	Reconnected,
	Denied,
	Failed,
}
impl Outcome {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Connected => "connected",
			Self::Reconnected => "reconnected",
			Self::Denied => "denied",
			Self::Failed => "failed",
		}
	}
}
#[derive(Debug, Serialize, schemars::JsonSchema)]
#[schemars(rename = "OAuthConnectionMetadata")]
pub struct Metadata {
	pub configured: bool,
	pub id: ConnectionId,
	pub tenant_id: TenantId,
	pub connected_by: IdentityId,
	pub resource: String,
	pub issuer: String,
	pub scopes: Vec<String>,
	pub state: ConnectionState,
	pub access_expires_at: Option<DateTime<Utc>>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
	pub revision: i64,
}
impl From<OAuthConnection> for Metadata {
	fn from(r: OAuthConnection) -> Self {
		let configured = matches!(r.client, ClientRef::Configured { .. });
		Self {
			configured,
			id: r.id,
			tenant_id: r.tenant_id,
			connected_by: r.connected_by,
			resource: r.resource,
			issuer: r.issuer,
			scopes: r.scopes,
			state: r.state,
			access_expires_at: r.access_expires_at,
			created_at: r.created_at,
			updated_at: r.updated_at,
			revision: r.revision,
		}
	}
}
pub struct Bearer {
	pub connection: ConnectionId,
	pub access_token: SecretString,
}
#[derive(Serialize, schemars::JsonSchema)]
#[schemars(rename = "ConnectionDisconnection")]
pub struct Disconnection {
	pub revoked: bool,
}
#[derive(Serialize, schemars::JsonSchema)]
#[schemars(rename = "ConnectionProbe")]
pub struct Probe {
	pub oauth: bool,
	pub scopes_supported: Option<Vec<String>>,
	pub issuer: Option<String>,
}
#[derive(Clone)]
pub struct DynamicClient {
	pub id: Uuid,
	pub tenant_id: TenantId,
	pub issuer: String,
	pub redirect_uri: String,
	pub client_id: String,
	pub secret_resource: String,
	pub pinned_version: String,
}
/// Durable fencing token for an in-flight OAuth refresh or version-pruning
/// pass (ADR 0234).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefreshClaim {
	pub connection: ConnectionId,
	pub owner_token: Uuid,
	pub generation: i64,
	pub base_revision: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
	Acquired(RefreshClaim),
	Busy,
	Uncertain {
		connection: ConnectionId,
		generation: i64,
		base_revision: i64,
		intent_version: Option<String>,
	},
}

/// Every operation executes in a short DB transaction; no DB transaction or
/// advisory lock ever spans OAuth HTTP, broker, or Secret Store I/O (ADR 0234).
/// All reads and writes are scoped to the Tenant. Recheck membership inside the
/// transaction and enforce an administrator's authority for grant administration.
/// Only live connections are listed. Revocation retains a tombstone for operation
/// history. A caller that uses a connection for a Workspace first checks that the
/// Tenant opened it to that Workspace.
#[async_trait]
pub trait Repository: Send + Sync {
	async fn list(&self, owner: &TenantAccess) -> Result<Vec<OAuthConnection>>;
	/// Returns the Tenant's existing connection for `resource`, or inserts `candidate`.
	async fn find_or_insert_pending(
		&self,
		owner: &TenantAccess,
		resource: &str,
		candidate: &OAuthConnection,
	) -> Result<(OAuthConnection, bool)>;
	/// Persists `row` only if the stored row still has `expected_revision`.
	async fn save_if_revision(
		&self,
		owner: &TenantAccess,
		expected_revision: i64,
		row: &OAuthConnection,
	) -> Result<()>;
	/// Requires a refresh before the next use of the access token, without
	/// touching a refresh that is under way: that one already replaces the
	/// token, and a new revision would fence its commit out after the refresh
	/// token was spent.
	async fn expire_access(
		&self,
		owner: &TenantAccess,
		id: ConnectionId,
		expected_revision: i64,
	) -> Result<()>;
	/// Atomically cancels pending attempts for `resource`, transitions `id` to
	/// `NeedsReconnection` and records that it is being disconnected, returning
	/// the updated row. No further grant can be saved into a disconnecting row.
	/// Repeating it returns the row unchanged, so that a repeated disconnection
	/// finishes one that was interrupted.
	async fn mark_disconnected_and_cancel(
		&self,
		owner: &TenantAccess,
		id: ConnectionId,
	) -> Result<OAuthConnection>;
	/// Whether `id` is being disconnected: its secrets are being destroyed.
	async fn is_disconnecting(&self, owner: &TenantAccess, id: ConnectionId) -> Result<bool>;
	/// Records a revoked tombstone for `id` only if its revision still matches.
	async fn finish_revocation(
		&self,
		owner: &TenantAccess,
		id: ConnectionId,
		expected_revision: i64,
	) -> Result<()>;
	/// Cancels every pending attempt and returns the Tenant's live rows.
	async fn cancel_attempts_and_list(&self, owner: &TenantAccess) -> Result<Vec<OAuthConnection>>;
	/// Acquires a durable refresh claim for `connection_id` at `expected_revision`.
	/// An expired `claimed` or `dispatched` claim advances to `uncertain` instead
	/// of silently authorizing another rotating refresh. A connection that needs
	/// reconnection can be claimed too, to recover a pair its refresh stored
	/// late; one that is being disconnected cannot.
	async fn acquire_refresh_claim(
		&self,
		owner: &TenantAccess,
		connection_id: ConnectionId,
		expected_revision: i64,
		lease_seconds: i64,
	) -> Result<ClaimOutcome>;
	/// Commits `state = 'dispatched'` and `intent_version` BEFORE dispatching a
	/// rotating refresh token request.
	async fn mark_refresh_dispatched(
		&self,
		owner: &TenantAccess,
		claim: RefreshClaim,
		intent_version: &str,
	) -> Result<()>;
	/// Saves refreshed token metadata and returns the claim to `idle` only if
	/// `claim`, `intent_version`, `base_revision`, and lease expiry still match.
	async fn commit_refresh_fenced(
		&self,
		owner: &TenantAccess,
		claim: RefreshClaim,
		intent_version: &str,
		row: &OAuthConnection,
	) -> Result<()>;
	/// Returns a `claimed` or `dispatched` claim to `idle` when no rotation occurred.
	async fn release_refresh_claim(
		&self,
		owner: &TenantAccess,
		claim: RefreshClaim,
		intent_version: Option<&str>,
	) -> Result<()>;
	/// Marks a `dispatched` claim as `uncertain` when the refresh outcome is unknown.
	async fn mark_refresh_uncertain(
		&self,
		owner: &TenantAccess,
		claim: RefreshClaim,
		intent_version: &str,
	) -> Result<()>;
	/// Resolves an `uncertain` claim at `expected_generation`, optionally saving
	/// a recovered receipt or terminal state, and clears the claim to `idle`.
	async fn resolve_uncertain_refresh(
		&self,
		owner: &TenantAccess,
		connection_id: ConnectionId,
		expected_generation: i64,
		updated: Option<&OAuthConnection>,
	) -> Result<()>;

	async fn prune_candidates(
		&self,
		owner: &TenantAccess,
		after: Option<Uuid>,
		limit: usize,
	) -> Result<Vec<OAuthConnection>>;
	async fn dynamic_client(
		&self,
		tenant_id: TenantId,
		issuer: &str,
		redirect_uri: &str,
	) -> Result<Option<DynamicClient>>;
	/// Returns the winner of a concurrent registration. The loser destroys its unused resource.
	async fn cache_client(&self, client: &DynamicClient) -> Result<DynamicClient>;
	/// The registration stored for the same server and redirect as `client`,
	/// read under the lock that orders registrations. One whose answer was lost
	/// has ended by then, so this tells whether it took effect.
	async fn settled_client(&self, client: &DynamicClient) -> Result<Option<DynamicClient>>;
	async fn dynamic_clients(&self, tenant_id: TenantId) -> Result<Vec<DynamicClient>>;
	async fn delete_dynamic_client(&self, tenant_id: TenantId, id: Uuid) -> Result<()>;
	async fn answer_requests(&self, owner: &TenantAccess, resource: &str) -> Result<()>;
}

const REFRESH_LEASE_SECONDS: i64 = 60;
const REFRESH_BUSY_RETRIES: usize = 20;
const REFRESH_BUSY_MS: u64 = 50;
#[derive(Serialize, Deserialize)]
struct Stored {
	access_token: String,
	refresh_token: Option<String>,
	expires_at: Option<DateTime<Utc>>,
	scope: Vec<String>,
	redirect_uri: String,
	#[serde(default)]
	replacement: Option<Intent>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Intent {
	connection: ConnectionId,
	revision: i64,
	pin: String,
}
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Journal {
	Tokens(Stored),
	Intent { refresh_intent: Intent },
}
fn seal<T: Serialize>(v: &T) -> Result<SecretString> {
	Ok(serde_json::to_string(v)?.into())
}
fn unavailable() -> Error {
	Error::upstream(
		crate::upstream::Service::OAuth,
		"use connection",
		domain::CONNECTION_UNAVAILABLE,
	)
}
fn admit(row: &OAuthConnection, expected: Option<ConnectionId>) -> Result<()> {
	if expected.is_some_and(|id| id != row.id) {
		return Err(required());
	}
	Ok(())
}
/// Whether the access token outlasts the next call without a refresh.
pub fn fresh(row: &OAuthConnection) -> bool {
	row.access_expires_at
		.is_none_or(|t| t > Utc::now() + Duration::seconds(60))
}
fn required() -> Error {
	Error::Invalid(domain::CONNECTION_REQUIRED.into())
}
fn gone(r: Result<()>) -> Result<()> {
	match r {
		Err(Error::NotFound(_)) => Ok(()),
		r => r,
	}
}

pub struct Service {
	pub repository: Arc<dyn Repository>,
	pub store: Arc<dyn Store>,
	pub reader: Option<Arc<dyn KeyMaterialReader>>,
	pub calls: Option<Arc<dyn ConnectionCalls>>,
	pub discovery: Arc<dyn OAuthDiscovery>,
	pub tokens: Arc<dyn OAuthTokens>,
	pub policy: Arc<dyn ConnectionPolicy>,
}
impl Service {
	fn reader(&self) -> Result<&dyn KeyMaterialReader> {
		self.reader.as_deref().ok_or_else(unavailable)
	}

	pub async fn list(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
	) -> Result<Vec<Metadata>> {
		let mut rows = self.repository.list(owner).await?;
		if rows.iter().any(|r| r.tenant_id != owner.tenant_id()) {
			return Err(required());
		}
		for row in &mut rows {
			// A failed recovery leaves the recorded state to show; the next
			// call tries again.
			let _ = self.recover_given_up(outside, owner, row).await;
		}
		Ok(rows.into_iter().map(Into::into).collect())
	}
	/// `endpoint` is the configured transport URL. Discovery initializes that exact URL: a
	/// server mounted only at `/mcp/` may not answer its canonical form `/mcp`.
	pub async fn probe(&self, endpoint: &str) -> Result<Probe> {
		domain::canonical_resource(endpoint)?;
		let prm = self.discovery.protected_resource(endpoint).await?;
		Ok(match prm {
			None => Probe {
				oauth: false,
				scopes_supported: None,
				issuer: None,
			},
			Some(p) => Probe {
				oauth: true,
				scopes_supported: p.scopes_supported,
				issuer: p.authorization_servers.first().cloned(),
			},
		})
	}
	// Keep the browser-bound fields explicit alongside the declared tool bounds.
	#[allow(clippy::too_many_arguments)]
	pub async fn begin(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		resource: &str,
		requested: &[String],
		tool: Option<&ToolGrant>,
		redirect_uri: &Url,
		return_to: &str,
	) -> Result<Begin> {
		owner.require_administrator(owner.tenant_id())?;
		// The canonical form is the Connection's identity and resource indicator; discovery
		// probes the configured transport URL itself (see `probe`).
		let endpoint = resource;
		let resource = domain::canonical_resource(endpoint)?;
		let declared = if let Some(tool) = tool {
			if domain::canonical_resource(&tool.endpoint)? != resource {
				return Err(Error::Invalid(
					"connection tool does not name this MCP resource".into(),
				));
			}
			Some(tool.scopes.as_slice())
		} else {
			None
		};
		let prm = self
			.discovery
			.protected_resource(endpoint)
			.await?
			.ok_or_else(|| Error::Invalid("this MCP server does not require OAuth".into()))?;
		if domain::canonical_resource(&prm.resource)? != resource {
			return Err(Error::Invalid("OAuth resource metadata mismatch".into()));
		}
		let issuer = prm.authorization_servers.first().ok_or_else(|| {
			Error::Invalid("MCP server advertises no authorization server".into())
		})?;
		let server = self.discovery.authorization_server(issuer).await?;
		if !server
			.code_challenge_methods_supported
			.iter()
			.any(|m| m == "S256")
		{
			return Err(Error::Invalid(
				"authorization server must support PKCE S256".into(),
			));
		}
		let ceiling = self
			.policy
			.scope_ceiling(outside, owner.tenant_id(), &resource)
			.await?;
		let scopes = domain::admissible_scopes(
			requested,
			declared,
			prm.scopes_supported.as_deref(),
			ceiling.as_deref(),
		)?;
		let client = self
			.pick_client(outside, owner, &server, redirect_uri)
			.await?;
		self.begin_grant(
			outside,
			owner,
			resource,
			server,
			scopes,
			client,
			redirect_uri,
			return_to,
		)
		.await
	}

	#[allow(clippy::too_many_arguments)]
	pub async fn begin_configured(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		issuer: &str,
		resource: &str,
		requested: &[String],
		redirect_uri: &Url,
		return_to: &str,
	) -> Result<Begin> {
		owner.require_administrator(owner.tenant_id())?;
		let client = self
			.registered_client(outside, owner, issuer)
			.await?
			.ok_or_else(|| Error::Invalid("Register the OAuth Client before connecting.".into()))?;
		let provider = client
			.provider
			.as_ref()
			.ok_or_else(|| Error::Invalid("The OAuth Client needs provider endpoints.".into()))?;
		provider.validate()?;
		let resource = domain::canonical_resource(resource)?;
		if resource != domain::canonical_resource(&provider.resource)? {
			return Err(Error::Invalid(
				"OAuth resource does not match the provider".into(),
			));
		}
		let ceiling = self
			.policy
			.scope_ceiling(outside, owner.tenant_id(), &resource)
			.await?;
		let scopes = domain::admissible_scopes(
			if requested.is_empty() {
				&provider.scopes
			} else {
				requested
			},
			Some(&provider.scopes),
			None,
			ceiling.as_deref(),
		)?;
		let mut server = AuthorizationServer::configured(&provider.token_endpoint)?;
		server.issuer = client.issuer.clone();
		server.authorization_endpoint =
			Url::parse(&provider.authorization_endpoint).map_err(|_| unavailable())?;
		let reference = ClientRef::Configured {
			client: client.id,
			token_endpoint: provider.token_endpoint.clone(),
		};
		let credentials = ClientCredentials {
			client_id: client.client_id.clone(),
			client_secret: None,
		};
		self.begin_grant(
			outside,
			owner,
			resource,
			server,
			scopes,
			(reference, credentials),
			redirect_uri,
			return_to,
		)
		.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn begin_grant(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		resource: String,
		server: AuthorizationServer,
		scopes: Vec<String>,
		(client_ref, credentials): (ClientRef, ClientCredentials),
		redirect_uri: &Url,
		return_to: &str,
	) -> Result<Begin> {
		let issuer = &server.issuer;
		let existing = self.repository.list(owner).await?.into_iter().find(|r| {
			r.tenant_id == owner.tenant_id()
				&& r.state != ConnectionState::Revoked
				&& r.resource == resource
		});
		// A disconnection that is under way or was interrupted destroys whatever
		// this connection's resource holds. Finish it: the new grant then starts
		// a new connection with a resource of its own.
		let existing = match existing {
			Some(row) if self.repository.is_disconnecting(owner, row.id).await? => {
				match self.disconnect(outside, owner, row.id).await {
					Ok(_) | Err(Error::NotFound(_)) => None,
					Err(error) => return Err(error),
				}
			}
			existing => existing,
		};
		let row = match existing {
			Some(r) => r,
			None => {
				let id = Uuid::now_v7();
				let now = Utc::now();
				self.store
					.create_connection(outside, owner.tenant_id(), id)
					.await?;
				let secret_resource = self.store.connection_resource(id);
				let candidate = OAuthConnection {
					id: id.into(),
					tenant_id: owner.tenant_id(),
					connected_by: owner.identity_id(),
					resource: resource.clone(),
					issuer: issuer.clone(),
					client: client_ref.clone(),
					scopes: scopes.clone(),
					secret_resource: secret_resource.clone(),
					pinned_version: String::new(),
					state: ConnectionState::Pending,
					access_expires_at: None,
					refresh_expires_at: None,
					created_at: now,
					updated_at: now,
					revision: 1,
				};
				let (winner, inserted) = match self
					.repository
					.find_or_insert_pending(owner, &resource, &candidate)
					.await
				{
					Ok(result) => result,
					Err(error) => {
						// A refused start leaves no resource that no row names.
						if error.is_forbidden() {
							let _ = self
								.store
								.delete(outside, owner.tenant_id(), &secret_resource)
								.await;
						}
						return Err(error);
					}
				};
				if !inserted {
					let _ = gone(
						self.store
							.delete(outside, owner.tenant_id(), &secret_resource)
							.await,
					);
				}
				winner
			}
		};
		if row.tenant_id != owner.tenant_id()
			|| row.state == ConnectionState::Revoked
			|| row.resource != resource
		{
			return Err(required());
		}
		let state = SecretString::from(random_secret());
		let verifier = SecretString::from(random_secret());
		let mut url = server.authorization_endpoint;
		url.query_pairs_mut()
			.append_pair("response_type", "code")
			.append_pair("client_id", &credentials.client_id)
			.append_pair("redirect_uri", redirect_uri.as_str())
			.append_pair("state", state.expose_secret())
			.append_pair("code_challenge", &challenge(&verifier))
			.append_pair("code_challenge_method", "S256")
			.append_pair("scope", &scopes.join(" "));
		if !server.configured {
			url.query_pairs_mut().append_pair("resource", &resource);
		}
		Ok(Begin {
			authorization_url: url.into(),
			state,
			pending: Pending {
				tenant_id: owner.tenant_id(),
				connected_by: owner.identity_id(),
				resource,
				issuer: issuer.clone(),
				client: client_ref,
				scopes,
				pkce_verifier: verifier.expose_secret().into(),
				redirect_uri: redirect_uri.to_string(),
				return_to: return_to.into(),
				connection: row.id,
				revision: row.revision,
			},
		})
	}
	async fn registered_client(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		issuer: &str,
	) -> Result<Option<domain::OAuthClient>> {
		let client = self
			.policy
			.registered_client(outside, owner.tenant_id(), issuer)
			.await?;
		if client
			.as_ref()
			.is_some_and(|client| client.tenant_id != owner.tenant_id() || client.issuer != issuer)
		{
			return Err(required());
		}
		Ok(client)
	}

	async fn pick_client(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		server: &AuthorizationServer,
		redirect_uri: &Url,
	) -> Result<(ClientRef, ClientCredentials)> {
		if let Some(client) = self
			.registered_client(outside, owner, &server.issuer)
			.await?
		{
			if client.provider.is_some() {
				return Err(Error::Invalid(
					"Start this OAuth Connection with its configured issuer.".into(),
				));
			}
			let secret = match (&client.secret_resource, &client.pinned_version) {
				(Some(r), Some(v)) if self.calls.is_none() => Some(
					self.reader()?
						.read(outside, owner.tenant_id(), r, v)
						.await?,
				),
				(Some(_), Some(_)) => None,
				(None, None) => None,
				_ => return Err(unavailable()),
			};
			return Ok((
				ClientRef::Registered { client: client.id },
				ClientCredentials {
					client_id: client.client_id.clone(),
					client_secret: secret,
				},
			));
		}
		let cached = self
			.repository
			.dynamic_client(owner.tenant_id(), &server.issuer, redirect_uri.as_str())
			.await?;
		let cached = if let Some(cached) = cached {
			cached
		} else {
			let issued = self
				.discovery
				.register(server, redirect_uri, "Aidash")
				.await?;
			let id = Uuid::now_v7();
			let resource = self.store.connection_resource(id);
			let pin = if issued.client_secret.is_some() {
				self.store
					.create_connection(outside, owner.tenant_id(), id)
					.await?;
				let payload = seal(
					&serde_json::json!({"client_secret":issued.client_secret.as_ref().map(ExposeSecret::expose_secret)}),
				)?;
				let written = self
					.store
					.add_client_version(
						outside,
						owner.tenant_id(),
						&resource,
						ClientBinding {
							configured_resource: None,
							issuer: server.issuer.clone(),
							client_id: issued.client_id.clone(),
							redirect_uri: Some(redirect_uri.to_string()),
						},
						&payload,
					)
					.await;
				if written.is_err() {
					// No row names this resource yet.
					let _ = self
						.store
						.delete(outside, owner.tenant_id(), &resource)
						.await;
				}
				written?
			} else {
				String::new()
			};
			let candidate = DynamicClient {
				id,
				tenant_id: owner.tenant_id(),
				issuer: server.issuer.clone(),
				redirect_uri: redirect_uri.to_string(),
				client_id: issued.client_id,
				secret_resource: resource.clone(),
				pinned_version: pin,
			};
			let cached = match self.repository.cache_client(&candidate).await {
				Ok(winner) => Ok(winner),
				// The commit may have taken effect without an answer. Asked
				// again, the cache returns the row that was stored.
				Err(_) => self.repository.cache_client(&candidate).await,
			};
			let winner = match cached {
				Ok(winner) => winner,
				Err(error) => {
					match self.repository.settled_client(&candidate).await {
						Ok(stored) if stored.as_ref().is_none_or(|row| row.id != id) => {
							let _ = self
								.store
								.delete(outside, owner.tenant_id(), &resource)
								.await;
						}
						_ => tracing::warn!(
							"an unconfirmed OAuth registration keeps its client secret"
						),
					}
					return Err(error);
				}
			};
			if winner.id != id {
				gone(
					self.store
						.delete(outside, owner.tenant_id(), &resource)
						.await,
				)?;
			}
			winner
		};
		if cached.tenant_id != owner.tenant_id()
			|| cached.issuer != server.issuer
			|| cached.redirect_uri != redirect_uri.as_str()
		{
			return Err(required());
		}
		let client_secret = if self.calls.is_none() && !cached.pinned_version.is_empty() {
			let secret = self
				.reader()?
				.read(
					outside,
					owner.tenant_id(),
					&cached.secret_resource,
					&cached.pinned_version,
				)
				.await?;
			let payload: serde_json::Value =
				serde_json::from_str(secret.expose_secret()).map_err(|_| unavailable())?;
			payload["client_secret"]
				.as_str()
				.map(|s| SecretString::from(s.to_owned()))
		} else {
			None
		};
		Ok((
			ClientRef::Dynamic {
				client_id: cached.client_id.clone(),
			},
			ClientCredentials {
				client_id: cached.client_id,
				client_secret,
			},
		))
	}
	async fn exchange_grant(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		p: &Pending,
	) -> Result<ExchangeGrant> {
		use aidash_capability::connection::ClientKind;
		let (client_id, client) = match &p.client {
			ClientRef::Registered { client: id } | ClientRef::Configured { client: id, .. } => {
				let c = self
					.registered_client(outside, owner, &p.issuer)
					.await?
					.filter(|c| c.id == *id)
					.ok_or_else(required)?;
				let reference = match (c.secret_resource, c.pinned_version) {
					(Some(_), Some(_)) => Some(ClientSecretRef {
						kind: ClientKind::Registered,
						id: c.id,
					}),
					(None, None) => None,
					_ => return Err(unavailable()),
				};
				(c.client_id, reference)
			}
			ClientRef::Dynamic { client_id } => {
				let c =
					self.repository
						.dynamic_client(owner.tenant_id(), &p.issuer, &p.redirect_uri)
						.await?
						.filter(|c| {
							c.tenant_id == owner.tenant_id()
								&& c.issuer == p.issuer && c.redirect_uri == p.redirect_uri
								&& &c.client_id == client_id
						})
						.ok_or_else(required)?;
				let reference = if c.pinned_version.is_empty() {
					None
				} else {
					Some(ClientSecretRef {
						kind: ClientKind::Dynamic,
						id: c.id,
					})
				};
				(c.client_id, reference)
			}
		};
		Ok(ExchangeGrant {
			configured: matches!(p.client, ClientRef::Configured { .. }),
			issuer: match &p.client {
				ClientRef::Configured { token_endpoint, .. } => token_endpoint.clone(),
				_ => p.issuer.clone(),
			},
			resource: p.resource.clone(),
			client_id,
			client,
			redirect_uri: p.redirect_uri.clone(),
		})
	}
	/// Metadata-only resolution for Cloud. Every route rechecks the current pin.
	pub async fn brokered_connection(
		&self,
		owner: &TenantAccess,
		resource: &str,
	) -> Result<ConnectionId> {
		let resource = domain::canonical_resource(resource)?;
		let row = self.active_row(owner, &resource).await?;
		Ok(row.id)
	}
	pub async fn brokered_route(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		resource: &str,
		call: SecretCall,
	) -> Result<SecretRoute> {
		self.brokered_route_inner(outside, owner, resource, None, call)
			.await
	}
	/// A cached session must never switch to a replacement connection between
	/// its identity check and token minting. Recheck before minting the route.
	pub async fn brokered_route_for(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		resource: &str,
		connection: ConnectionId,
		call: SecretCall,
	) -> Result<SecretRoute> {
		self.brokered_route_inner(outside, owner, resource, Some(connection), call)
			.await
	}
	async fn brokered_route_inner(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		resource: &str,
		expected: Option<ConnectionId>,
		call: SecretCall,
	) -> Result<SecretRoute> {
		let calls = self.calls.as_ref().ok_or_else(unavailable)?;
		call.check_tenant(owner.tenant_id())?;
		crate::workspace_secrets::connection_forward_rest(resource, &call.destination)?;
		let resource = domain::canonical_resource(resource)?;
		let mut row = self.active_row(owner, &resource).await?;
		admit(&row, expected)?;
		if !fresh(&row)
			&& let Some(claim) = self
				.acquire_refresh_claim_waiting(outside, owner, &mut row, expected)
				.await?
		{
			if let Err(error) = self
				.repository
				.mark_refresh_dispatched(owner, claim, "broker")
				.await
			{
				let _ = self
					.repository
					.release_refresh_claim(owner, claim, None)
					.await;
				return Err(error);
			}
			match calls
				.refresh(row.tenant_id, row.id, numeric_pin(&row.pinned_version)?)
				.await
			{
				Ok(receipt) => {
					let requested = row.scopes.clone();
					if let Err(error) = apply_receipt(&mut row, &receipt, &requested) {
						let _ = self
							.repository
							.mark_refresh_uncertain(owner, claim, "broker")
							.await;
						return Err(error);
					}
					if let Err(error) = self
						.repository
						.commit_refresh_fenced(owner, claim, "broker", &row)
						.await
					{
						let _ = self
							.repository
							.mark_refresh_uncertain(owner, claim, "broker")
							.await;
						return Err(error);
					}
				}
				Err(RefreshFailure::Terminal) => {
					row.state = ConnectionState::NeedsReconnection;
					row.updated_at = Utc::now();
					row.revision += 1;
					if let Err(error) = self
						.repository
						.commit_refresh_fenced(owner, claim, "broker", &row)
						.await
					{
						let _ = self
							.repository
							.mark_refresh_uncertain(owner, claim, "broker")
							.await;
						return Err(error);
					}
					return Err(required());
				}
				// The broker may have stored the rotated pair: the next call
				// asks it again for the same pin (ADR 0100).
				Err(RefreshFailure::Ambiguous(_)) => {
					let _ = self
						.repository
						.mark_refresh_uncertain(owner, claim, "broker")
						.await;
					return Err(unavailable());
				}
				Err(RefreshFailure::Unavailable(e)) => {
					let _ = self
						.repository
						.release_refresh_claim(owner, claim, Some("broker"))
						.await;
					return Err(e);
				}
			}
		}
		let route = calls
			.route(
				row.tenant_id,
				row.id,
				numeric_pin(&row.pinned_version)?,
				call,
			)
			.await?;
		if route.tenant_id != owner.tenant_id() {
			return Err(required());
		}
		Ok(route)
	}

	async fn grant_server(&self, issuer: &str, client: &ClientRef) -> Result<AuthorizationServer> {
		match client {
			ClientRef::Configured { token_endpoint, .. } => {
				AuthorizationServer::configured(token_endpoint)
			}
			_ => self.discovery.authorization_server(issuer).await,
		}
	}
	async fn credentials(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		issuer: &str,
		client: &ClientRef,
		redirect_uri: &str,
	) -> Result<ClientCredentials> {
		match client {
			ClientRef::Registered { client: id } | ClientRef::Configured { client: id, .. } => {
				let c = self
					.registered_client(outside, owner, issuer)
					.await?
					.filter(|c| c.id == *id)
					.ok_or_else(required)?;
				Ok(ClientCredentials {
					client_id: c.client_id,
					client_secret: match (c.secret_resource, c.pinned_version) {
						(Some(r), Some(v)) => Some(
							self.reader()?
								.read(outside, owner.tenant_id(), &r, &v)
								.await?,
						),
						(None, None) => None,
						_ => return Err(unavailable()),
					},
				})
			}
			ClientRef::Dynamic { client_id } => {
				let c = self
					.repository
					.dynamic_client(owner.tenant_id(), issuer, redirect_uri)
					.await?
					.filter(|c| {
						c.tenant_id == owner.tenant_id()
							&& c.issuer == issuer && c.redirect_uri == redirect_uri
							&& c.client_id == *client_id
					})
					.ok_or_else(required)?;
				// A public Dynamic client pins no version, and the broker holds a
				// Cloud client's secret: both mirror the cached-client path above.
				let client_secret = if self.calls.is_none() && !c.pinned_version.is_empty() {
					let secret = self
						.reader()?
						.read(
							outside,
							owner.tenant_id(),
							&c.secret_resource,
							&c.pinned_version,
						)
						.await?;
					let payload: serde_json::Value =
						serde_json::from_str(secret.expose_secret()).map_err(|_| unavailable())?;
					payload["client_secret"]
						.as_str()
						.map(|s| SecretString::from(s.to_owned()))
				} else {
					None
				};
				Ok(ClientCredentials {
					client_id: c.client_id,
					client_secret,
				})
			}
		}
	}
	/// The transport consumes the pending state once and verifies its browser/session and live actor first.
	pub async fn complete(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		pending: Pending,
		code: Option<&str>,
		error: Option<&str>,
	) -> Result<Outcome> {
		owner.require_administrator(pending.tenant_id)?;
		if owner.identity_id() != pending.connected_by {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			));
		}
		if error.is_some() || code.is_none() {
			return Ok(if error == Some("access_denied") {
				Outcome::Denied
			} else {
				Outcome::Failed
			});
		}
		let mut row = self
			.repository
			.list(owner)
			.await?
			.into_iter()
			.find(|r| {
				r.tenant_id == owner.tenant_id()
					&& r.state != ConnectionState::Revoked
					&& r.id == pending.connection
					&& r.resource == pending.resource
					&& r.revision == pending.revision
			})
			.ok_or_else(|| Error::Conflict("connection changed while authorizing".into()))?;
		row.connected_by = owner.identity_id();
		if let Some(calls) = &self.calls {
			let grant = self.exchange_grant(outside, owner, &pending).await?;
			let receipt = calls
				.exchange(
					owner.tenant_id(),
					row.id,
					grant,
					code.unwrap_or_default(),
					&SecretString::from(pending.pkce_verifier.clone()),
				)
				.await?;
			let previous = row.state != ConnectionState::Pending;
			if let Err(error) = apply_receipt(&mut row, &receipt, &pending.scopes) {
				let _ = calls
					.revoke(owner.tenant_id(), row.id, &receipt.version)
					.await;
				let _ = self
					.store
					.destroy(
						outside,
						row.tenant_id,
						&format!("{}/versions/{}", row.secret_resource, receipt.version),
					)
					.await;
				return Err(error);
			}
			row.client = pending.client;
			row.issuer = pending.issuer;
			row.state = ConnectionState::Active;
			if let Err(e) = self
				.repository
				.save_if_revision(owner, pending.revision, &row)
				.await
			{
				match self.settled(owner, &row, &e).await {
					Settled::Stored => {}
					Settled::Refused => {
						let _ = calls
							.revoke(owner.tenant_id(), row.id, &receipt.version)
							.await;
						let _ = self
							.store
							.destroy(outside, row.tenant_id, &row.pinned_version)
							.await;
						return Err(e);
					}
					Settled::Unknown => return Err(e),
				}
			}

			self.repository
				.answer_requests(owner, &row.resource)
				.await?;
			return Ok(if previous {
				Outcome::Reconnected
			} else {
				Outcome::Connected
			});
		}
		let server = self.grant_server(&pending.issuer, &pending.client).await?;
		let client = self
			.credentials(
				outside,
				owner,
				&pending.issuer,
				&pending.client,
				&pending.redirect_uri,
			)
			.await?;
		let redirect = Url::parse(&pending.redirect_uri).map_err(|_| unavailable())?;
		let issued = self
			.tokens
			.exchange(
				&server,
				&client,
				code.unwrap_or_default(),
				&SecretString::from(pending.pkce_verifier),
				&redirect,
				&pending.resource,
			)
			.await?;
		let previous = row.state != ConnectionState::Pending;
		let mut stored = match stored(&issued, None, &pending.scopes, None) {
			Ok(v) => v,
			Err(e) => {
				let token = issued
					.refresh_token
					.as_ref()
					.unwrap_or(&issued.access_token);
				let _ = self.tokens.revoke(&server, &client, token).await;
				return Err(e);
			}
		};
		stored.redirect_uri = pending.redirect_uri;
		let replaced = row.pinned_version.clone();
		let written = async {
			let pin = self
				.store
				.add_version(
					outside,
					owner.tenant_id(),
					&row.secret_resource,
					&seal(&stored)?,
				)
				.await?;
			row.pinned_version = pin;
			row.client = pending.client;
			row.issuer = pending.issuer;
			row.scopes = stored.scope.clone();
			row.access_expires_at = stored.expires_at;
			row.state = ConnectionState::Active;
			row.updated_at = Utc::now();
			row.revision += 1;
			self.repository
				.save_if_revision(owner, pending.revision, &row)
				.await
		}
		.await;
		if let Err(e) = written {
			let added = row.pinned_version != replaced;
			let settled = if added {
				self.settled(owner, &row, &e).await
			} else {
				Settled::Refused
			};
			match settled {
				Settled::Stored => {}
				Settled::Refused => {
					let token = SecretString::from(
						stored
							.refresh_token
							.clone()
							.unwrap_or(stored.access_token.clone()),
					);
					let _ = self.tokens.revoke(&server, &client, &token).await;
					if added {
						let _ = self
							.store
							.destroy(outside, row.tenant_id, &row.pinned_version)
							.await;
					}
					return Err(e);
				}
				Settled::Unknown => return Err(e),
			}
		}

		self.repository
			.answer_requests(owner, &row.resource)
			.await?;
		Ok(if previous {
			Outcome::Reconnected
		} else {
			Outcome::Connected
		})
	}
	/// What became of the grant that `row` names, after its save ended with
	/// `error`. Reads the connection after the failed short transaction ended.
	async fn settled(&self, owner: &TenantAccess, row: &OAuthConnection, error: &Error) -> Settled {
		let stored = self
			.repository
			.list(owner)
			.await
			.map(|rows| rows.into_iter().find(|stored| stored.id == row.id));
		match stored {
			Ok(Some(stored)) if stored.pinned_version == row.pinned_version => Settled::Stored,
			_ if error.is_refusal() => Settled::Refused,
			// Each change raises the revision by one, so a connection that is
			// not past this one never held the grant.
			Ok(stored)
				if stored
					.as_ref()
					.is_none_or(|stored| stored.revision <= row.revision) =>
			{
				Settled::Refused
			}
			Ok(_) | Err(_) => {
				tracing::warn!("an OAuth grant is kept: its commit is unconfirmed");
				Settled::Unknown
			}
		}
	}
	async fn read(
		&self,
		outside: &mut crate::OutsideTx,
		row: &OAuthConnection,
		pin: &str,
	) -> Result<Journal> {
		let secret = self
			.reader()?
			.read(outside, row.tenant_id, &row.secret_resource, pin)
			.await
			.map_err(|_| unavailable())?;
		serde_json::from_str(secret.expose_secret()).map_err(|_| unavailable())
	}
	/// Scan one page from the server's credential reconciliation pass.
	pub async fn prune_page(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		after: Option<Uuid>,
	) -> Result<crate::provider_credentials::Reconciliation> {
		use crate::provider_credentials::{RECONCILIATION_BATCH_SIZE, Reconciliation};
		let rows = self
			.repository
			.prune_candidates(owner, after, RECONCILIATION_BATCH_SIZE)
			.await?;
		let next = if rows.len() == RECONCILIATION_BATCH_SIZE {
			rows.last().map(|row| row.id.get())
		} else {
			None
		};
		let mut result = Reconciliation {
			next,
			cleaned: 0,
			failed: 0,
		};
		for row in rows {
			match self.prune(outside, owner, &row).await {
				Ok(true) => result.cleaned += 1,
				Ok(false) => {}
				Err(_) => result.failed += 1,
			}
		}
		Ok(result)
	}

	async fn prune(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		candidate: &OAuthConnection,
	) -> Result<bool> {
		if candidate.tenant_id != owner.tenant_id() {
			return Err(required());
		}
		let ClaimOutcome::Acquired(claim) = self
			.repository
			.acquire_refresh_claim(
				owner,
				candidate.id,
				candidate.revision,
				REFRESH_LEASE_SECONDS,
			)
			.await?
		else {
			return Ok(false);
		};
		let result = async {
			let Some(row) = self.repository.list(owner).await?.into_iter().find(|row| {
				row.tenant_id == owner.tenant_id()
					&& row.id == candidate.id
					&& row.revision == candidate.revision
					&& row.state == ConnectionState::Active
					&& row.pinned_version == candidate.pinned_version
			}) else {
				return Ok(false);
			};
			let current = numeric_pin(&row.pinned_version)?;
			let versions = self
				.store
				.versions(outside, row.tenant_id, &row.secret_resource)
				.await?;
			// A newer version can be an uncommitted refresh intent or receipt. Only
			// the route's recovery protocol can resolve it. Keep the whole journal.
			if !versions.contains(&row.pinned_version) {
				return Ok(false);
			}
			let mut older = Vec::new();
			for pin in &versions {
				let version = numeric_pin(pin)?;
				match (version.len(), version).cmp(&(current.len(), current)) {
					std::cmp::Ordering::Greater => return Ok(false),
					std::cmp::Ordering::Less => older.push(pin),
					std::cmp::Ordering::Equal => {}
				}
			}
			for pin in &older {
				gone(self.store.destroy(outside, row.tenant_id, pin).await)?;
			}
			Ok(!older.is_empty())
		}
		.await;
		let _ = self
			.repository
			.release_refresh_claim(owner, claim, None)
			.await;
		result
	}
	/// A durable intent is never replayed after an uncertain refresh. A receipt
	/// written before a database commit can instead finish that exact rotation.
	async fn recover_uncertain(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		row: &mut OAuthConnection,
		generation: i64,
		intent_version: Option<&str>,
	) -> Result<()> {
		if self.calls.is_some() {
			// A broker version seals the pin it replaced, so asking again for
			// the old pin returns the same rotation. If the response was lost
			// before a version was stored, the broker reports that the
			// connection needs reconnection (ADR 0100).
			return self
				.repository
				.resolve_uncertain_refresh(owner, row.id, generation, None)
				.await;
		}
		let base = Intent {
			connection: row.id,
			revision: row.revision,
			pin: row.pinned_version.clone(),
		};
		let (intent, receipts) = self.scan_journal(outside, row, &base).await?;
		match Recovery::oauth(intent || intent_version.is_some(), receipts) {
			Recovery::Current => {
				self.repository
					.resolve_uncertain_refresh(owner, row.id, generation, None)
					.await
			}
			Recovery::Commit((pin, s)) => {
				adopt(row, pin, s);
				self.repository
					.resolve_uncertain_refresh(owner, row.id, generation, Some(row))
					.await
			}
			Recovery::Reconnect => {
				row.state = ConnectionState::NeedsReconnection;
				row.updated_at = Utc::now();
				row.revision += 1;
				self.repository
					.resolve_uncertain_refresh(owner, row.id, generation, Some(row))
					.await
			}
		}
	}
	/// Whether the refresh that started from `base` left its intent, and the
	/// pairs it stored.
	async fn scan_journal(
		&self,
		outside: &mut crate::OutsideTx,
		row: &OAuthConnection,
		base: &Intent,
	) -> Result<(bool, Vec<(String, Stored)>)> {
		let mut intent = false;
		let mut receipts = Vec::new();
		for pin in self
			.store
			.versions(outside, row.tenant_id, &row.secret_resource)
			.await?
		{
			if pin == row.pinned_version {
				continue;
			}
			match self.read(outside, row, &pin).await? {
				Journal::Intent { refresh_intent } if refresh_intent == *base => intent = true,
				Journal::Tokens(s) if s.replacement.as_ref() == Some(base) => {
					receipts.push((pin, s))
				}
				_ => {}
			}
		}
		Ok((intent, receipts))
	}
	/// Adopts the pair of a refresh that stored it only after another call had
	/// recorded that the connection needs reconnection. That record kept the pin
	/// and is the one change since the refresh's base. Without exactly one pair
	/// of that refresh nothing is written and `row` stays as it is.
	async fn recover_given_up(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		row: &mut OAuthConnection,
	) -> Result<()> {
		// The broker keeps its own rotations (ADR 0100).
		if self.calls.is_some() || row.state != ConnectionState::NeedsReconnection {
			return Ok(());
		}
		let base = Intent {
			connection: row.id,
			revision: row.revision - 1,
			pin: row.pinned_version.clone(),
		};
		// A journal that cannot be read proves nothing: the owner is still
		// asked to reconnect.
		let Ok((_, receipts)) = self.scan_journal(outside, row, &base).await else {
			return Ok(());
		};
		let Recovery::Commit((pin, s)) = Recovery::oauth(true, receipts) else {
			return Ok(());
		};
		let mut recovered = row.clone();
		adopt(&mut recovered, pin.clone(), s);
		match self
			.repository
			.acquire_refresh_claim(owner, row.id, row.revision, REFRESH_LEASE_SECONDS)
			.await?
		{
			ClaimOutcome::Acquired(claim) => {
				if let Err(error) = self
					.repository
					.mark_refresh_dispatched(owner, claim, &pin)
					.await
				{
					let _ = self
						.repository
						.release_refresh_claim(owner, claim, None)
						.await;
					return Err(error);
				}
				if let Err(error) = self
					.repository
					.commit_refresh_fenced(owner, claim, &pin, &recovered)
					.await
				{
					let _ = self
						.repository
						.mark_refresh_uncertain(owner, claim, &pin)
						.await;
					return Err(error);
				}
			}
			// An earlier recovery of this pair was interrupted.
			ClaimOutcome::Uncertain { generation, .. } => {
				self.repository
					.resolve_uncertain_refresh(owner, row.id, generation, Some(&recovered))
					.await?;
			}
			ClaimOutcome::Busy => return Err(unavailable()),
		}
		*row = recovered;
		Ok(())
	}
	/// The connection for one call, after a pair that its refresh stored late
	/// was recovered.
	async fn usable_row(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		resource: &str,
	) -> Result<OAuthConnection> {
		let mut row = self.live_row(owner, resource).await?;
		match self.recover_given_up(outside, owner, &mut row).await {
			Ok(()) if row.state == ConnectionState::Active => Ok(row),
			Ok(()) => Err(required()),
			// The connection changed since it was read.
			Err(Error::Conflict(_)) => self.active_row(owner, resource).await,
			Err(error) => Err(error),
		}
	}
	async fn active_row(&self, owner: &TenantAccess, resource: &str) -> Result<OAuthConnection> {
		let row = self.live_row(owner, resource).await?;
		if row.state != ConnectionState::Active {
			return Err(required());
		}
		Ok(row)
	}
	async fn live_row(&self, owner: &TenantAccess, resource: &str) -> Result<OAuthConnection> {
		self.repository
			.list(owner)
			.await?
			.into_iter()
			.find(|r| {
				r.tenant_id == owner.tenant_id()
					&& r.state != ConnectionState::Revoked
					&& r.resource == resource
			})
			.ok_or_else(required)
	}
	/// Claims the refresh of `row`. `None` means that it needs none any more:
	/// another call refreshed it, or an interrupted refresh was recovered. The
	/// connection can change while this waits, so `row` is read and admitted
	/// again.
	async fn acquire_refresh_claim_waiting(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		row: &mut OAuthConnection,
		expected: Option<ConnectionId>,
	) -> Result<Option<RefreshClaim>> {
		for _ in 0..REFRESH_BUSY_RETRIES {
			let read = row.revision;
			let outcome = self
				.repository
				.acquire_refresh_claim(owner, row.id, read, REFRESH_LEASE_SECONDS)
				.await;
			let mut stale = None;
			match outcome {
				Ok(ClaimOutcome::Acquired(claim)) => return Ok(Some(claim)),
				// Another call may have committed since `row` was read.
				Err(error @ Error::Conflict(_)) => stale = Some(error),
				Err(error) => return Err(error),
				Ok(ClaimOutcome::Busy) => {
					tokio::time::sleep(std::time::Duration::from_millis(REFRESH_BUSY_MS)).await;
				}
				Ok(ClaimOutcome::Uncertain {
					generation,
					intent_version,
					..
				}) => {
					self.recover_uncertain(
						outside,
						owner,
						row,
						generation,
						intent_version.as_deref(),
					)
					.await?;
				}
			}
			*row = self.active_row(owner, &row.resource).await?;
			if let Some(error) = stale
				&& row.revision == read
			{
				return Err(error);
			}
			admit(row, expected)?;
			if fresh(row) {
				return Ok(None);
			}
		}
		Err(unavailable())
	}
	/// Forces the next call to refresh after a resource rejects its bearer.
	pub async fn invalidate(&self, owner: &TenantAccess, resource: &str) -> Result<()> {
		let resource = domain::canonical_resource(resource)?;
		let row = self.active_row(owner, &resource).await?;
		self.repository
			.expire_access(owner, row.id, row.revision)
			.await
	}
	pub async fn bearer(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		resource: &str,
	) -> Result<Bearer> {
		self.bearer_inner(outside, owner, resource, None)
			.await
			.map_err(|e| match e {
				Error::Invalid(ref code) if code == domain::CONNECTION_REQUIRED => e,
				_ => unavailable(),
			})
	}
	pub async fn bearer_for(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		resource: &str,
		expected: ConnectionId,
	) -> Result<Bearer> {
		self.bearer_inner(outside, owner, resource, Some(expected))
			.await
	}
	async fn bearer_inner(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		resource: &str,
		expected: Option<ConnectionId>,
	) -> Result<Bearer> {
		if self.calls.is_some() {
			return Err(unavailable());
		}
		let resource = domain::canonical_resource(resource)?;
		let mut row = self.usable_row(outside, owner, &resource).await?;
		admit(&row, expected)?;
		if fresh(&row) {
			let Journal::Tokens(old) = self.read(outside, &row, &row.pinned_version).await? else {
				return Err(unavailable());
			};
			return Ok(Bearer {
				connection: row.id,
				access_token: old.access_token.into(),
			});
		}
		let Some(claim) = self
			.acquire_refresh_claim_waiting(outside, owner, &mut row, expected)
			.await?
		else {
			let Journal::Tokens(old) = self.read(outside, &row, &row.pinned_version).await? else {
				return Err(unavailable());
			};
			return Ok(Bearer {
				connection: row.id,
				access_token: old.access_token.into(),
			});
		};
		let Journal::Tokens(old) = (match self.read(outside, &row, &row.pinned_version).await {
			Ok(journal) => journal,
			Err(error) => {
				let _ = self
					.repository
					.release_refresh_claim(owner, claim, None)
					.await;
				return Err(error);
			}
		}) else {
			let _ = self
				.repository
				.release_refresh_claim(owner, claim, None)
				.await;
			return Err(unavailable());
		};
		let Some(refresh) = old.refresh_token.as_ref() else {
			row.state = ConnectionState::NeedsReconnection;
			row.updated_at = Utc::now();
			row.revision += 1;
			self.repository
				.mark_refresh_dispatched(owner, claim, "missing-refresh-token")
				.await?;
			self.repository
				.commit_refresh_fenced(owner, claim, "missing-refresh-token", &row)
				.await?;
			return Err(required());
		};
		let server = match self.grant_server(&row.issuer, &row.client).await {
			Ok(server) => server,
			Err(_) => {
				let _ = self
					.repository
					.release_refresh_claim(owner, claim, None)
					.await;
				return Err(unavailable());
			}
		};
		// The callback URI is persisted with the encrypted token payload's client cache key.
		let redirect = match self.redirect_for(outside, &row).await {
			Ok(redirect) => redirect,
			Err(error) => {
				let _ = self
					.repository
					.release_refresh_claim(owner, claim, None)
					.await;
				return Err(error);
			}
		};
		let client = match self
			.credentials(outside, owner, &row.issuer, &row.client, &redirect)
			.await
		{
			Ok(client) => client,
			Err(error) => {
				let _ = self
					.repository
					.release_refresh_claim(owner, claim, None)
					.await;
				return Err(error);
			}
		};
		let intent = Intent {
			connection: row.id,
			revision: row.revision,
			pin: row.pinned_version.clone(),
		};
		let intent_pin = match self
			.store
			.add_version(
				outside,
				row.tenant_id,
				&row.secret_resource,
				&seal(&Journal::Intent {
					refresh_intent: intent.clone(),
				})?,
			)
			.await
		{
			Ok(intent_pin) => intent_pin,
			Err(error) => {
				let _ = self
					.repository
					.release_refresh_claim(owner, claim, None)
					.await;
				return Err(error);
			}
		};
		// Commit `dispatched` + `intent_version` BEFORE contacting the token endpoint.
		if let Err(error) = self
			.repository
			.mark_refresh_dispatched(owner, claim, &intent_pin)
			.await
		{
			let _ = gone(
				self.store
					.destroy(outside, row.tenant_id, &intent_pin)
					.await,
			);
			let _ = self
				.repository
				.release_refresh_claim(owner, claim, None)
				.await;
			return Err(error);
		}
		let rotation = aidash_domain::rotation::Intent::written(&intent_pin);
		let issued = match self
			.tokens
			.refresh(
				&server,
				&client,
				&SecretString::from(refresh.clone()),
				&row.resource,
			)
			.await
		{
			Ok(v) => v,
			Err(RefreshFailure::Unavailable(_)) => {
				gone(
					self.store
						.destroy(outside, row.tenant_id, &intent_pin)
						.await,
				)?;
				let _ = self
					.repository
					.release_refresh_claim(owner, claim, Some(&intent_pin))
					.await;
				return Err(unavailable());
			}
			Err(RefreshFailure::Terminal) => {
				row.state = ConnectionState::NeedsReconnection;
				row.updated_at = Utc::now();
				row.revision += 1;
				self.repository
					.commit_refresh_fenced(owner, claim, &intent_pin, &row)
					.await?;
				return Err(required());
			}
			Err(RefreshFailure::Ambiguous(_)) => {
				let _ = self
					.repository
					.mark_refresh_uncertain(owner, claim, &intent_pin)
					.await;
				return Err(unavailable());
			}
		};
		let stored = match stored(&issued, Some(&old), &row.scopes, Some(intent)) {
			Ok(stored) => stored,
			Err(error) => {
				let _ = self
					.tokens
					.revoke(
						&server,
						&client,
						issued
							.refresh_token
							.as_ref()
							.unwrap_or(&issued.access_token),
					)
					.await;
				let _ = self
					.repository
					.mark_refresh_uncertain(owner, claim, &intent_pin)
					.await;
				return Err(error);
			}
		};
		let receipt = rotation.received(stored);
		let pin = match self
			.store
			.add_version(
				outside,
				row.tenant_id,
				&row.secret_resource,
				&seal(receipt.value())?,
			)
			.await
		{
			Ok(pin) => pin,
			Err(error) => {
				let _ = self
					.tokens
					.revoke(
						&server,
						&client,
						issued
							.refresh_token
							.as_ref()
							.unwrap_or(&issued.access_token),
					)
					.await;
				let _ = self
					.repository
					.mark_refresh_uncertain(owner, claim, &intent_pin)
					.await;
				return Err(error);
			}
		};
		let version = receipt.persisted(pin);
		let stored = version.value();
		row.pinned_version = version.pin().to_owned();
		row.access_expires_at = stored.expires_at;
		row.scopes = stored.scope.clone();
		row.updated_at = Utc::now();
		row.revision += 1;
		if let Err(error) = self
			.repository
			.commit_refresh_fenced(owner, claim, &intent_pin, &row)
			.await
		{
			let _ = self
				.repository
				.mark_refresh_uncertain(owner, claim, &intent_pin)
				.await;
			return Err(error);
		}
		let (_, stored) = version.committed();
		Ok(Bearer {
			connection: row.id,
			access_token: stored.access_token.into(),
		})
	}
	async fn redirect_for(
		&self,
		outside: &mut crate::OutsideTx,
		row: &OAuthConnection,
	) -> Result<String> {
		// Dynamic caches may contain multiple redirect URIs; the exact grant key is
		// kept in its private Store envelope, alongside tokens.
		let secret = self
			.reader()?
			.read(
				outside,
				row.tenant_id,
				&row.secret_resource,
				&row.pinned_version,
			)
			.await?;
		let value: serde_json::Value = serde_json::from_str(secret.expose_secret())?;
		value["redirect_uri"]
			.as_str()
			.map(str::to_owned)
			.ok_or_else(unavailable)
	}
	pub async fn disconnect(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
		id: ConnectionId,
	) -> Result<Disconnection> {
		owner.require_administrator(owner.tenant_id())?;
		// Commit access closure and cancel pending attempts before deleting any secrets.
		let row = self
			.repository
			.mark_disconnected_and_cancel(owner, id)
			.await?;
		if row.tenant_id != owner.tenant_id() || row.id != id {
			return Err(required());
		}
		if let Some(calls) = &self.calls {
			let mut revoked = true;
			for pin in self.held_versions(outside, &row).await? {
				if calls
					.revoke(row.tenant_id, row.id, numeric_pin(&pin)?)
					.await
					.is_err()
				{
					revoked = false
				}
				gone(self.store.destroy(outside, row.tenant_id, &pin).await)?;
			}
			gone(
				self.store
					.delete_emptied(outside, row.tenant_id, &row.secret_resource)
					.await,
			)?;
			self.finish_disconnection(owner, &row).await?;
			return Ok(Disconnection { revoked });
		}
		let mut revoked = true;
		let server = self.grant_server(&row.issuer, &row.client).await;
		let redirect = self.redirect_for(outside, &row).await;
		let client = match redirect {
			Ok(ref r) => {
				self.credentials(outside, owner, &row.issuer, &row.client, r)
					.await
			}
			Err(_) => Err(unavailable()),
		};
		for pin in self.held_versions(outside, &row).await? {
			match self.read(outside, &row, &pin).await {
				Ok(Journal::Tokens(t)) => {
					let token = SecretString::from(t.refresh_token.unwrap_or(t.access_token));
					match (&server, &client) {
						(Ok(s), Ok(c)) => {
							if self.tokens.revoke(s, c, &token).await.is_err() {
								revoked = false;
							}
						}
						_ => revoked = false,
					}
				}
				Ok(Journal::Intent { .. }) => {}
				Err(_) => revoked = false,
			}
			gone(self.store.destroy(outside, row.tenant_id, &pin).await)?;
		}
		gone(
			self.store
				.delete_emptied(outside, row.tenant_id, &row.secret_resource)
				.await,
		)?;
		self.finish_disconnection(owner, &row).await?;
		Ok(Disconnection { revoked })
	}
	/// The versions left to destroy. A disconnection that ran at the same time
	/// may have deleted the resource already.
	async fn held_versions(
		&self,
		outside: &mut crate::OutsideTx,
		row: &OAuthConnection,
	) -> Result<Vec<String>> {
		match self
			.store
			.versions(outside, row.tenant_id, &row.secret_resource)
			.await
		{
			Err(Error::NotFound(_)) => Ok(Vec::new()),
			versions => versions,
		}
	}
	async fn finish_disconnection(
		&self,
		owner: &TenantAccess,
		row: &OAuthConnection,
	) -> Result<()> {
		let deleted = self
			.repository
			.finish_revocation(owner, row.id, row.revision)
			.await;
		if matches!(deleted, Err(Error::Conflict(_)))
			&& self
				.repository
				.list(owner)
				.await?
				.iter()
				.all(|stored| stored.id != row.id)
		{
			// Another disconnection of the same connection finished first.
			return Ok(());
		}
		deleted
	}
	pub async fn retire_tenant(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &TenantAccess,
	) -> Result<()> {
		let tenant_id = owner.tenant_id();
		owner.require_owner(tenant_id)?;
		for row in self.repository.cancel_attempts_and_list(owner).await? {
			if row.tenant_id != tenant_id {
				return Err(required());
			}
			self.disconnect(outside, owner, row.id).await?;
		}
		for client in self.repository.dynamic_clients(tenant_id).await? {
			if client.tenant_id != tenant_id {
				return Err(required());
			}
			for pin in self
				.store
				.versions(outside, tenant_id, &client.secret_resource)
				.await?
			{
				gone(self.store.destroy(outside, tenant_id, &pin).await)?;
			}
			gone(
				self.store
					.delete(outside, tenant_id, &client.secret_resource)
					.await,
			)?;
			self.repository
				.delete_dynamic_client(tenant_id, client.id)
				.await?;
		}
		Ok(())
	}
}
/// Pins a pair that a refresh of `row` stored.
fn adopt(row: &mut OAuthConnection, pin: String, pair: Stored) {
	row.state = ConnectionState::Active;
	row.pinned_version = pin;
	row.access_expires_at = pair.expires_at;
	row.scopes = pair.scope;
	row.updated_at = Utc::now();
	row.revision += 1;
}
fn numeric_pin(pin: &str) -> Result<&str> {
	let v = pin.rsplit('/').next().ok_or_else(unavailable)?;
	if !aidash_capability::connection::version_valid(v) {
		return Err(unavailable());
	}
	Ok(v)
}
/// What became of a grant whose save ended with an error.
enum Settled {
	/// The connection names it; only the answer was lost.
	Stored,
	/// No connection names it, and none will.
	Refused,
	/// A connection may name it. A disconnection finds it and revokes it.
	Unknown,
}

fn apply_receipt(row: &mut OAuthConnection, receipt: &Receipt, requested: &[String]) -> Result<()> {
	if !aidash_capability::connection::version_valid(&receipt.version) {
		return Err(unavailable());
	}
	let scopes = receipt
		.scope
		.as_ref()
		.map(|s| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
		.unwrap_or_else(|| requested.to_vec());
	row.scopes = domain::admissible_scopes(&scopes, Some(requested), None, None)?;
	row.access_expires_at = receipt
		.expires_in
		.map(|n| {
			i64::try_from(n)
				.ok()
				.and_then(Duration::try_seconds)
				.and_then(|d| Utc::now().checked_add_signed(d))
				.ok_or_else(unavailable)
		})
		.transpose()?;
	row.pinned_version = format!("{}/versions/{}", row.secret_resource, receipt.version);
	row.updated_at = Utc::now();
	row.revision += 1;
	Ok(())
}

fn stored(
	tokens: &Tokens,
	old: Option<&Stored>,
	requested: &[String],
	replacement: Option<Intent>,
) -> Result<Stored> {
	if tokens.access_token.expose_secret().is_empty() {
		return Err(unavailable());
	}
	let expires_at = match tokens.expires_in {
		Some(n) => Some(
			Utc::now()
				.checked_add_signed(
					Duration::try_seconds(i64::try_from(n).map_err(|_| unavailable())?)
						.ok_or_else(unavailable)?,
				)
				.ok_or_else(unavailable)?,
		),
		None => None,
	};
	let scope = tokens
		.scope
		.as_ref()
		.map(|s| s.split_whitespace().map(str::to_owned).collect())
		.unwrap_or_else(|| requested.to_vec());
	let scope = domain::admissible_scopes(&scope, Some(requested), None, None)?;
	Ok(Stored {
		access_token: tokens.access_token.expose_secret().into(),
		refresh_token: tokens
			.refresh_token
			.as_ref()
			.map(|s| s.expose_secret().to_owned())
			.or_else(|| old.and_then(|o| o.refresh_token.clone())),
		expires_at,
		scope,
		redirect_uri: old.map(|o| o.redirect_uri.clone()).unwrap_or_default(),
		replacement,
	})
}

#[cfg(test)]
mod tests;
