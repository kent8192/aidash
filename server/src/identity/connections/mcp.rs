//! MCP discovery and the browser grant. Only the original Owner session may
//! consume a pending grant. No network call spans the Workspace lock.
use super::*;
use aidash_domain::oauth_connections::{admissible_scopes, canonical_resource};
use aidash_integrations::oauth::McpOAuth;
use app::{
	plan_connections::RefreshFailure,
	ports::oauth::{AuthorizationServer, ClientCredentials, OAuthDiscovery, OAuthTokens, Tokens},
	workspaces::token_hash,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

fn token() -> Result<SecretString> {
	let mut bytes = [0u8; 32];
	getrandom::fill(&mut bytes).map_err(|_| Error::Internal("Cannot create OAuth state".into()))?;
	Ok(URL_SAFE_NO_PAD.encode(bytes).into())
}

fn redirect(store: &Store) -> Result<Url> {
	let mut url = store
		.identity
		.login
		.as_ref()
		.ok_or(Error::Unauthorized)?
		.callback
		.clone();
	url.set_path("/auth/connections/callback");
	Ok(url)
}

#[derive(serde::Serialize, Deserialize)]
struct Attempt {
	state: [u8; 32],
	browser: [u8; 32],
	verifier: String,
	redirect: String,
	expires: DateTime<Utc>,
}

// This projection is stored only in an encrypted version. In particular,
// never put the PKCE verifier or a token in the settings JSON column.
#[derive(serde::Serialize, Deserialize)]
pub(super) struct Grant {
	resource: String,
	issuer: String,
	token_endpoint: String,
	revocation_endpoint: Option<String>,
	client_id: String,
	client_secret: Option<String>,
	scopes: Vec<String>,
	attempt: Option<Attempt>,
	access: Option<String>,
	refresh: Option<String>,
}

impl Grant {
	fn client(&self) -> ClientCredentials {
		ClientCredentials {
			client_id: self.client_id.clone(),
			client_secret: self.client_secret.clone().map(Into::into),
		}
	}

	fn server(&self) -> Result<AuthorizationServer> {
		let endpoint = Url::parse(&self.token_endpoint).map_err(|_| missing())?;
		Ok(AuthorizationServer {
			configured: false,
			issuer: self.issuer.clone(),
			authorization_endpoint: endpoint.clone(),
			token_endpoint: endpoint,
			registration_endpoint: None,
			revocation_endpoint: self
				.revocation_endpoint
				.as_deref()
				.map(Url::parse)
				.transpose()
				.map_err(|_| missing())?,
			scopes_supported: None,
			code_challenge_methods_supported: vec!["S256".into()],
		})
	}

	async fn persist(
		&self,
		store: &Store,
		tx: &mut AtomicTransaction,
		row: &mut Connection,
	) -> Result<()> {
		let ws = row.workspace_id.into();
		let key = format!("aidash-store/connections/{}", row.id);
		let resource = match &row.secret_resource {
			None => resource(ws, key),
			Some(previous) if previous == &key => Resource::objects()
				.filter(Resource::field_workspace_id().eq(row.workspace_id))
				.filter(Resource::field_resource().eq(&key))
				.all_with_executor(tx)
				.await?
				.pop()
				.filter(|r| r.pinned_version == row.pinned_version && r.retired_at.is_none())
				.ok_or_else(missing)?,
			_ => return Err(missing()),
		};
		let sealed = SecretString::from(serde_json::to_string(self)?);
		let version = write(store, tx, resource, &sealed).await?;
		row.secret_resource = Some(version.resource);
		row.pinned_version = version.pinned_version;
		Ok(())
	}

	async fn read(store: &Store, tx: &mut AtomicTransaction, row: &Connection) -> Result<Self> {
		let key = format!("aidash-store/connections/{}", row.id);
		if row.secret_resource.as_ref() != Some(&key)
			|| row.settings["oauth"] != true
			|| row.revoked_at.is_some()
		{
			return Err(missing());
		}
		let sealed = read(
			store,
			tx,
			row.workspace_id.into(),
			&key,
			row.pinned_version.as_deref(),
		)
		.await?;
		let grant: Self = serde_json::from_str(sealed.expose_secret()).map_err(|_| missing())?;
		if grant.resource != indicator(row)? {
			return Err(missing());
		}
		Ok(grant)
	}

	async fn install(
		mut self,
		store: &Store,
		tx: &mut AtomicTransaction,
		row: &mut Connection,
		tokens: Tokens,
		now: DateTime<Utc>,
	) -> Result<SecretString> {
		if let Some(scope) = tokens.scope {
			let issued = scope
				.split_ascii_whitespace()
				.map(str::to_owned)
				.collect::<Vec<_>>();
			self.scopes = admissible_scopes(
				&issued,
				None,
				None,
				(!self.scopes.is_empty()).then_some(self.scopes.as_slice()),
			)?;
		}
		let access = tokens.access_token;
		if access.expose_secret().is_empty() {
			return Err(missing());
		}
		self.access = Some(access.expose_secret().into());
		self.attempt = None;
		if let Some(refresh) = tokens.refresh_token {
			self.refresh = Some(refresh.expose_secret().into());
		}
		row.access_expires_at = tokens
			.expires_in
			.map(|secs| {
				i64::try_from(secs)
					.ok()
					.and_then(Duration::try_seconds)
					.and_then(|t| now.checked_add_signed(t))
					.filter(|until| *until > now)
					.ok_or_else(missing)
			})
			.transpose()?;
		row.state = "active".into();
		row.revision += 1;
		row.updated_at = now;
		self.persist(store, tx, row).await?;
		row.put(tx).await?;
		Ok(access)
	}

	pub(super) async fn revoke(self, outside: &mut OutsideTx) -> Result<()> {
		let server = self.server()?;
		let client = self.client();
		if let Some(token) = self.refresh.or(self.access) {
			outside
				.exclusive(async || {
					McpOAuth::new()?
						.revoke(&server, &client, &token.into())
						.await
				})
				.await?;
		}
		Ok(())
	}
}

fn indicator(row: &Connection) -> Result<String> {
	let [host] = row.allowed_destinations.as_slice() else {
		return Err(Error::Invalid(
			"A single OAuth grant can authorize only one destination".into(),
		));
	};
	Ok(canonical_resource(&format!("https://{host}"))?)
}

pub(super) async fn begin(
	store: &Store,
	outside: &mut OutsideTx,
	mut row: Connection,
	request: &Request,
	provider: &dyn OAuthDiscovery,
) -> Result<Reply> {
	let ws = row.workspace_id.into();
	let browser = login::cookie(request, "aidash-session")?;
	let resource = indicator(&row)?;
	let redirect = redirect(store)?;
	let (server, client) = outside
		.exclusive(async || {
			let protected = provider
				.protected_resource(&resource)
				.await?
				.ok_or_else(|| {
					Error::Invalid("This service does not advertise MCP OAuth".into())
				})?;
			if canonical_resource(&protected.resource)? != resource {
				return Err(denied());
			}
			let issuer = protected
				.authorization_servers
				.first()
				.ok_or_else(missing)?;
			let server = provider.authorization_server(issuer).await?;
			if &server.issuer != issuer
				|| !server
					.code_challenge_methods_supported
					.iter()
					.any(|method| method == "S256")
			{
				return Err(Error::Invalid(
					"The authorization server must support S256".into(),
				));
			}
			let client = provider.register(&server, &redirect, "Aidash").await?;
			Ok((server, client))
		})
		.await?;
	let state = SecretString::from(format!("{ws}.{}.{}", row.id, token()?.expose_secret()));
	let verifier = token()?;
	let mut url = server.authorization_endpoint;
	url.query_pairs_mut()
		.append_pair("response_type", "code")
		.append_pair("client_id", &client.client_id)
		.append_pair("redirect_uri", redirect.as_str())
		.append_pair("state", state.expose_secret())
		.append_pair("resource", &resource)
		.append_pair("code_challenge_method", "S256")
		.append_pair(
			"code_challenge",
			&app::provider_authorization::challenge(&verifier),
		);
	let pending = Grant {
		resource,
		issuer: server.issuer,
		token_endpoint: server.token_endpoint.into(),
		revocation_endpoint: server.revocation_endpoint.map(Into::into),
		client_id: client.client_id,
		client_secret: client.client_secret.map(|s| s.expose_secret().to_owned()),
		scopes: vec![],
		access: None,
		refresh: None,
		attempt: Some(Attempt {
			state: token_hash(&state),
			browser: token_hash(&browser),
			verifier: verifier.expose_secret().into(),
			redirect: redirect.into(),
			expires: Utc::now() + Duration::minutes(app::oauth_connections::LIFETIME_MINUTES),
		}),
	};
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			access(tx, ws, row.created_by.into(), true).await?;
			row.settings = json!({"oauth":true});
			row.state = "pending".into();
			pending.persist(store, tx, &mut row).await?;
			row.add(tx).await?;
			let mut response = summary(&row);
			response["authorization_url"] = json!(url.as_str());
			let mut reply = Reply::json(response)?;
			reply
				.headers
				.insert("cache-control", HeaderValue::from_static("no-store"));
			Ok(reply)
		})
		.await
}

pub(in crate::identity) async fn callback(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	req: &Request,
	provider: &dyn OAuthTokens,
) -> Result<()> {
	let browser = login::cookie(req, "aidash-session")?;
	let state = req.query.get("state").ok_or(Error::Unauthorized)?;
	let mut parts = state.split('.');
	let ws: WorkspaceId = parts.next().ok_or(Error::Unauthorized)?.parse()?;
	let id: ConnectionId = parts.next().ok_or(Error::Unauthorized)?.parse()?;
	let code = req
		.query
		.get("code")
		.filter(|v| !v.is_empty())
		.ok_or(Error::Unauthorized)?;
	let redirect = redirect(store)?;
	let (grant, verifier, revision) = store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			access(tx, ws, person, true).await?;
			let mut row = find_connection(tx, ws, id).await?;
			if row.created_by != person.get() || row.state != "pending" {
				return Err(Error::Unauthorized);
			}
			let mut grant = Grant::read(store, tx, &row).await?;
			let proof = grant.attempt.take().ok_or(Error::Unauthorized)?;
			if proof.browser != token_hash(&browser)
				|| proof.state != token_hash(&state.clone().into())
				|| proof.redirect != redirect.as_str()
				|| proof.expires <= Utc::now()
				|| req.query.get("iss").is_some_and(|iss| iss != &grant.issuer)
			{
				return Err(Error::Unauthorized);
			}
			// Spend before dispatch. A lost response cannot replay the code.
			row.state = "needs_reconnection".into();
			row.revision += 1;
			row.updated_at = Utc::now();
			row.put(tx).await?;
			Ok((grant, SecretString::from(proof.verifier), row.revision))
		})
		.await?;
	let server = grant.server()?;
	let client = grant.client();
	let tokens = outside
		.exclusive(async || {
			provider
				.exchange(
					&server,
					&client,
					code,
					&verifier,
					&redirect,
					&grant.resource,
				)
				.await
		})
		.await?;
	store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			access(tx, ws, person, true).await?;
			let mut row = find_connection(tx, ws, id).await?;
			if row.revision != revision || row.state != "needs_reconnection" {
				return Err(missing());
			}
			grant
				.install(store, tx, &mut row, tokens, Utc::now())
				.await?;
			Ok(())
		})
		.await
}

pub(super) enum Resolution {
	Broker,
	Access(SecretString),
	Refresh(Box<Rotation>),
	Reconnect,
}

pub(super) struct Rotation {
	ws: WorkspaceId,
	connection: ConnectionId,
	owner: Uuid,
	grant: Grant,
}

fn clear(row: &mut Connection) {
	row.refresh_owner = None;
	row.refresh_lease_until = None;
	row.refresh_base_revision = None;
	row.refresh_intent_version = None;
	row.refresh_state = "idle".into();
}

pub(super) async fn reserve(
	store: &Store,
	tx: &mut AtomicTransaction,
	mut row: Connection,
	now: DateTime<Utc>,
) -> Result<Resolution> {
	if row.refresh_state != "idle" {
		if row.refresh_lease_until.is_some_and(|until| until <= now) {
			row.refresh_owner = None;
			row.refresh_lease_until = None;
			row.refresh_state = "uncertain".into();
			row.state = "needs_reconnection".into();
			row.put(tx).await?;
			return Ok(Resolution::Reconnect);
		}
		return Err(Error::Unavailable("Connection rotation in progress".into()));
	}
	let grant = Grant::read(store, tx, &row).await?;
	if row.access_expires_at.is_none_or(|until| until > now) {
		return Ok(Resolution::Access(grant.access.ok_or_else(missing)?.into()));
	}
	if grant.refresh.is_none() {
		row.state = "needs_reconnection".into();
		row.put(tx).await?;
		return Ok(Resolution::Reconnect);
	}
	let owner = Uuid::now_v7();
	row.refresh_owner = Some(owner);
	row.refresh_state = "dispatched".into();
	row.refresh_generation += 1;
	row.refresh_base_revision = Some(row.revision);
	row.refresh_lease_until = Some(now + Duration::seconds(60));
	row.refresh_intent_version = row.pinned_version.clone();
	row.put(tx).await?;
	Ok(Resolution::Refresh(Box::new(Rotation {
		ws: row.workspace_id.into(),
		connection: row.id.into(),
		owner,
		grant,
	})))
}

impl Rotation {
	pub(super) async fn perform(
		self,
		store: &Store,
		outside: &mut OutsideTx,
		provider: &dyn OAuthTokens,
	) -> Result<SecretString> {
		let Self {
			ws,
			connection,
			owner,
			mut grant,
		} = self;
		let server = grant.server()?;
		let client = grant.client();
		let refresh = SecretString::from(grant.refresh.take().ok_or_else(missing)?);
		let outcome = outside
			.exclusive(async || {
				provider
					.refresh(&server, &client, &refresh, &grant.resource)
					.await
			})
			.await;
		// A dropped worker leaves a durable "dispatched" intent. Expiry
		// transitions that grant to uncertain, never to another dispatch.
		store
			.pool
			.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
				let now = crate::lock_workspace(tx, ws).await?;
				let mut row = find_connection(tx, ws, connection).await?;
				if row.refresh_owner != Some(owner)
					|| row.refresh_state != "dispatched"
					|| row.refresh_lease_until.is_none_or(|t| t <= now)
					|| row.refresh_base_revision != Some(row.revision)
					|| row.refresh_intent_version != row.pinned_version
					|| row.state != "active"
				{
					return Err(missing());
				}
				match outcome {
					Ok(tokens) => {
						clear(&mut row);
						grant.refresh = Some(refresh.expose_secret().to_owned());
						return grant
							.install(store, tx, &mut row, tokens, now)
							.await
							.map(Some);
					}
					Err(RefreshFailure::Unavailable(_)) => clear(&mut row),
					Err(RefreshFailure::Terminal) => {
						clear(&mut row);
						row.state = "needs_reconnection".into();
					}
					Err(RefreshFailure::Ambiguous(_)) => {
						row.refresh_state = "uncertain".into();
						row.refresh_owner = None;
						row.refresh_lease_until = None;
						row.state = "needs_reconnection".into();
					}
				}
				row.put(tx).await?;
				Ok(None)
			})
			.await?
			.ok_or_else(missing)
	}
}

pub(super) async fn disconnect(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	person: IdentityId,
	id: ConnectionId,
) -> Result<()> {
	let (matched_scope, remote) = store
		.pool
		.atomic_with(outside, &DatabaseScope::of(ws), async |tx| {
			access(tx, ws, person, true).await?;
			let row = find_connection(tx, ws, id).await?;
			let remote = if row.settings["oauth"] == true && row.state == "active" {
				// Local revocation remains possible even after a provider outage
				// or loss of a decryption key.
				Grant::read(store, tx, &row).await.ok()
			} else {
				None
			};
			Ok((scope(&row), remote))
		})
		.await?;
	store
		.transact(outside, ws, |s, now| {
			// Pending grants cannot authorize operations, so they are absent
			// from the live admission projection. Include one only to revoke it.
			if !s.connections.iter().any(|r| r.connection_id == id) {
				s.connections.push(matched_scope);
			}
			s.revoke_connection(person, id, now)
		})
		.await?;
	if let Some(grant) = remote {
		let _ = grant.revoke(outside).await;
	}
	Ok(())
}

#[cfg(test)]
mod tests;
