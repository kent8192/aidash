//! MCP discovery and the browser grant. Only the original administrator's session may
//! consume a pending grant. No network call spans the Tenant lock.
use super::*;
use aidash_domain::oauth_connections::{admissible_scopes, canonical_resource};
use aidash_integrations::oauth::McpOAuth;
use app::{
	plan_connections::RefreshFailure,
	ports::oauth::{AuthorizationServer, ClientCredentials, OAuthDiscovery, OAuthTokens, Tokens},
	task_group::spawn_shielded_root,
	tenants::token_hash,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

pub(super) fn token() -> Result<SecretString> {
	let mut bytes = [0u8; 32];
	getrandom::fill(&mut bytes).map_err(|_| Error::Internal("Cannot create OAuth state".into()))?;
	Ok(URL_SAFE_NO_PAD.encode(bytes).into())
}

/// Where the page of a provider sends the browser back to.
pub(super) fn redirect(store: &Store) -> Result<Url> {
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

/// A sign-in that waits for its browser to come back. It has the PKCE verifier, so it is kept only
/// inside a sealed version.
#[derive(serde::Serialize, Deserialize)]
pub(super) struct Attempt {
	state: [u8; 32],
	browser: [u8; 32],
	verifier: String,
	redirect: String,
	expires: DateTime<Utc>,
}

impl Attempt {
	pub(super) fn new(
		state: &SecretString,
		browser: &SecretString,
		verifier: &SecretString,
		redirect: &Url,
		minutes: i64,
	) -> Self {
		Self {
			state: token_hash(state),
			browser: token_hash(browser),
			verifier: verifier.expose_secret().into(),
			redirect: redirect.as_str().into(),
			expires: Utc::now() + Duration::minutes(minutes),
		}
	}

	/// The verifier, for the browser that began and only in time.
	pub(super) fn verifier(
		self,
		state: &str,
		browser: &SecretString,
		redirect: &Url,
	) -> Result<SecretString> {
		if self.browser != token_hash(browser)
			|| self.state != token_hash(&state.to_owned().into())
			|| self.redirect != redirect.as_str()
			|| self.expires <= Utc::now()
		{
			return Err(Error::Unauthorized);
		}
		Ok(self.verifier.into())
	}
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
		let tenant = row.tenant_id.into();
		let key = credential_key(row.id.into());
		if row.credential_resource.as_ref().is_some_and(|k| k != &key) {
			return Err(missing());
		}
		let stored = match find_resource(tx, tenant, &key).await? {
			Some(stored) if stored.retired_at.is_some() => return Err(missing()),
			Some(stored) => stored,
			None => resource(tenant, key),
		};
		let sealed = SecretString::from(serde_json::to_string(self)?);
		row.credential_resource = Some(write(store, tx, stored, &sealed).await?.resource);
		Ok(())
	}

	async fn read(store: &Store, tx: &mut AtomicTransaction, row: &Connection) -> Result<Self> {
		let key = credential_key(row.id.into());
		if row.credential_resource.as_ref() != Some(&key)
			|| row.settings["oauth"] != true
			|| row.revoked_at.is_some()
		{
			return Err(missing());
		}
		let sealed = read(store, tx, row.tenant_id.into(), &key).await?;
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
	single_host(&hosts(row)?)
}

fn single_host(hosts: &[String]) -> Result<String> {
	let [host] = hosts else {
		return Err(Error::Invalid(
			"A single OAuth grant can authorize only one destination".into(),
		));
	};
	Ok(canonical_resource(&format!("https://{host}"))?)
}

pub(super) async fn begin(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	person: IdentityId,
	body: &New,
	request: &Request,
	provider: &dyn OAuthDiscovery,
) -> Result<Reply> {
	let browser = login::cookie(request, "aidash-session")?;
	// Ask every rule before the first request leaves.
	let connection = store
		.read_tenant(outside, tenant, |state, now| {
			let mut trial = state.clone();
			Ok(prepare(
				&mut trial,
				person,
				body,
				ConnectionState::Pending,
				now,
			)?)
		})
		.await?;
	let destinations: Vec<_> = connection.scope.destinations.iter().cloned().collect();
	let resource = single_host(&destinations)?;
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
	let state = SecretString::from(format!(
		"{tenant}.{}.{}",
		connection.id(),
		token()?.expose_secret()
	));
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
		attempt: Some(Attempt::new(
			&state,
			&browser,
			&verifier,
			&redirect,
			app::oauth_connections::LIFETIME_MINUTES,
		)),
	};
	let id = connection.id();
	let mut created = store
		.in_tenant(outside, tenant, async |tx| {
			let (state, mut row) = changed(tx, tenant, person, |state, _| {
				check_name(state, &connection.name)?;
				state.add_connection(person, connection)?;
				Ok(id)
			})
			.await?;
			row.settings = json!({"oauth":true});
			pending.persist(store, tx, &mut row).await?;
			row.put(tx).await?;
			Ok(summary(state.registry.connection(id)?))
		})
		.await?;
	created["authorization_url"] = json!(url.as_str());
	Reply::json(created)
}

pub(super) async fn callback(
	store: &Store,
	outside: &mut OutsideTx,
	person: IdentityId,
	req: &Request,
	provider: &dyn OAuthTokens,
) -> Result<()> {
	let browser = login::cookie(req, "aidash-session")?;
	let Answer {
		state,
		tenant,
		id,
		code,
	} = Answer::of(req)?;
	let redirect = redirect(store)?;
	let (grant, verifier, revision) = store
		.in_tenant(outside, tenant, async |tx| {
			access(tx, tenant, person, true).await?;
			let mut row = find_connection(tx, tenant, id).await?;
			if row.created_by != Some(person.get()) || row.state != "pending" {
				return Err(Error::Unauthorized);
			}
			let mut grant = Grant::read(store, tx, &row).await?;
			let proof = grant.attempt.take().ok_or(Error::Unauthorized)?;
			let verifier = proof.verifier(state, &browser, &redirect)?;
			if req.query.get("iss").is_some_and(|iss| iss != &grant.issuer) {
				return Err(Error::Unauthorized);
			}
			// Spend before dispatch. A lost response cannot replay the code.
			row.state = "needs_reconnection".into();
			row.revision += 1;
			row.updated_at = Utc::now();
			row.put(tx).await?;
			Ok((grant, verifier, row.revision))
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
	Ok(store
		.in_tenant(outside, tenant, async |tx| {
			access(tx, tenant, person, true).await?;
			let mut row = find_connection(tx, tenant, id).await?;
			if row.revision != revision || row.state != "needs_reconnection" {
				return Err(missing());
			}
			grant
				.install(store, tx, &mut row, tokens, Utc::now())
				.await?;
			Ok(())
		})
		.await?)
}

pub(super) enum Resolution {
	Broker,
	Access(SecretString),
	Refresh(Box<Rotation>),
	Reconnect,
}

pub(super) struct Rotation {
	tenant: TenantId,
	connection: ConnectionId,
	owner: Uuid,
	generation: i64,
	grant: Grant,
}

pub(super) fn clear(row: &mut Connection) {
	row.refresh_owner = None;
	row.refresh_lease_until = None;
	row.refresh_base_revision = None;
	row.refresh_intent_version = None;
	row.refresh_state = "idle".into();
}

/// The version of its grant that a Connection uses now.
async fn pinned(tx: &mut AtomicTransaction, row: &Connection) -> Result<Option<i64>> {
	Ok(match row.credential_resource.as_deref() {
		Some(key) => find_resource(tx, row.tenant_id.into(), key)
			.await?
			.and_then(|stored| stored.pinned_version),
		None => None,
	})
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
	row.refresh_intent_version = pinned(tx, &row).await?;
	row.put(tx).await?;
	Ok(Resolution::Refresh(Box::new(Rotation {
		tenant: row.tenant_id.into(),
		connection: row.id.into(),
		owner,
		generation: row.refresh_generation,
		grant,
	})))
}

impl Rotation {
	/// The provider takes the old refresh token back as soon as it answers. A Run that is cut off
	/// after that must not take the only copy of the new one with it.
	pub(super) async fn perform<P: OAuthTokens + Clone + 'static>(
		self,
		store: &Store,
		outside: &mut OutsideTx,
		provider: &P,
	) -> Result<SecretString> {
		let (store, provider) = (store.clone(), provider.clone());
		let rotated = spawn_shielded_root(outside, move |outside| {
			Box::pin(async move { self.rotate(&store, outside, &provider).await })
		});
		let rotated = rotated
			.try_join()
			.await
			.map_err(|_| Error::Unavailable("Connection rotation failed".into()))?;
		rotated.apply_refusal_note();
		rotated.value
	}

	async fn rotate(
		self,
		store: &Store,
		outside: &mut OutsideTx,
		provider: &dyn OAuthTokens,
	) -> Result<SecretString> {
		let Self {
			tenant,
			connection,
			owner,
			generation,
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
			.in_tenant(outside, tenant, async |tx| {
				let now = crate::store::clock(tx).await?;
				let mut row = find_connection(tx, tenant, connection).await?;
				// Nobody reconnected, disconnected or refreshed the Connection since.
				let is_current = row.refresh_generation == generation
					&& row.refresh_base_revision == Some(row.revision)
					&& row.refresh_intent_version == pinned(tx, &row).await?
					&& row.revoked_at.is_none();
				let is_owner = row.refresh_owner == Some(owner)
					&& row.refresh_state == "dispatched"
					&& row.state == "active";
				let is_in_time = row.refresh_lease_until.is_some_and(|until| until > now);
				// `reserve` gave up on this rotation when its lease ran out. The answer has come after
				// all, and nothing else is worth anything at the provider any more.
				let is_given_up = row.refresh_owner.is_none()
					&& row.refresh_state == "uncertain"
					&& row.state == "needs_reconnection";
				if !(is_current
					&& (is_owner && is_in_time || outcome.is_ok() && (is_owner || is_given_up)))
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
	tenant: TenantId,
	person: IdentityId,
	id: ConnectionId,
) -> Result<()> {
	let remote = store
		.in_tenant(outside, tenant, async |tx| {
			let (mut state, now) = tenants::load(tx, tenant).await?;
			let before = state.clone();
			let row = find_connection(tx, tenant, id).await?;
			let remote = if row.settings["oauth"] == true && row.state == "active" {
				// Local revocation remains possible even after a provider outage
				// or loss of a decryption key.
				Grant::read(store, tx, &row).await.ok()
			} else {
				None
			};
			state.revoke_connection(person, id, now)?;
			tenants::save(tx, &before, &state, now).await?;
			Ok(remote)
		})
		.await?;
	store.settle_tenant(outside, tenant).await?;
	if let Some(grant) = remote {
		let _ = grant.revoke(outside).await;
	}
	Ok(())
}

#[cfg(test)]
mod tests;
