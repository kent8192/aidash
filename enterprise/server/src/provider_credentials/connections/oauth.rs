// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Consume the browser grant before any exchange. PostgreSQL holds neither
//! an OAuth token nor a PKCE verifier. A broker receipt carries only a pin.
use super::*;
use aidash_capability::connection::{ClientKind, ClientSecretRef};
use aidash_domain::oauth_connections::canonical_resource;
use aidash_integrations::{oauth::McpOAuth, provider_authorization::OpenRouterAuthorization};
use app::{
	oauth_connections::{ExchangeGrant, LIFETIME_MINUTES, Receipt},
	ports::oauth::OAuthDiscovery,
	provider_authorization::{Exchange, challenge, key_digest, key_label},
	provider_credentials::ClientBinding,
	tenants::token_hash,
};
use chrono::Duration;
use http::HeaderValue;
use url::Url;

fn browser(req: &Request) -> Result<[u8; 32]> {
	let mut sessions = req
		.headers
		.get_all("cookie")
		.iter()
		.filter_map(|value| value.to_str().ok())
		.flat_map(|value| value.split(';'))
		.filter_map(|p| p.trim().strip_prefix("aidash-session="));
	let session = sessions
		.next()
		.filter(|s| !s.is_empty())
		.ok_or(Error::Unauthorized)?;
	if sessions.next().is_some() {
		return Err(Error::Unauthorized);
	}
	Ok(token_hash(&session.to_owned().into()))
}

fn callback_url() -> Result<Url> {
	let origin = crate::provider()?
		.map(|gcip| gcip.public_origin().to_owned())
		.or_else(|| std::env::var("AIDASH_OIDC_PUBLIC_ORIGIN").ok())
		.ok_or(Error::Unauthorized)?;
	let origin = origin.trim_end_matches('/');
	let url = Url::parse(&format!("{origin}/auth/connections/callback"))
		.map_err(|_| Error::Unauthorized)?;
	if url.origin().ascii_serialization() != origin || url.scheme() != "https" {
		return Err(Error::Unauthorized);
	}
	Ok(url)
}

fn string(row: &Connection, field: &str) -> Result<String> {
	row.settings[field]
		.as_str()
		.map(str::to_owned)
		.ok_or_else(missing)
}

pub(super) fn apply_receipt(
	row: &mut Connection,
	stored: &mut Resource,
	receipt: Receipt,
	now: DateTime<Utc>,
) -> Result<()> {
	if !aidash_capability::connection::version_valid(&receipt.version) {
		return Err(missing());
	}
	secrets::pin(stored, receipt.version.parse().map_err(|_| missing())?, now);
	row.access_expires_at = receipt
		.expires_in
		.map(|seconds| {
			i64::try_from(seconds)
				.ok()
				.and_then(Duration::try_seconds)
				.and_then(|d| now.checked_add_signed(d))
				.filter(|end| *end > now)
				.ok_or_else(missing)
		})
		.transpose()?;
	if let Some(scope) = receipt.scope {
		let issued = scope
			.split_ascii_whitespace()
			.map(str::to_owned)
			.collect::<Vec<_>>();
		row.settings["scopes"] = json!(aidash_domain::oauth_connections::admissible_scopes(
			&issued, None, None, None
		)?);
	}
	if receipt.refresh {
		row.settings["refresh"] = json!(true);
	}
	Ok(())
}

impl Managed {
	fn verifier(&self, tenant: TenantId, state: &str) -> Result<SecretString> {
		Ok(self
			.digest(tenant, b"aidash-connection-pkce-v1\0", state)?
			.into())
	}

	async fn mcp_authorization(
		&self,
		outside: &mut OutsideTx,
		row: &mut Connection,
		callback: &Url,
	) -> Result<Url> {
		self.calls()?;
		let tenant = TenantId::from(row.tenant_id);
		let destinations = hosts(row)?;
		let (Some(host), 1) = (destinations.first(), destinations.len()) else {
			return Err(denied());
		};
		let resource = canonical_resource(&format!("https://{host}"))?;
		let (server, client) = outside
			.exclusive(async || {
				let discovery = McpOAuth::new()?;
				let protected = discovery
					.protected_resource(&resource)
					.await?
					.ok_or_else(missing)?;
				let issuer = protected
					.authorization_servers
					.first()
					.ok_or_else(missing)?;
				if canonical_resource(&protected.resource)? != resource {
					return Err(denied());
				}
				let server = discovery.authorization_server(issuer).await?;
				if &server.issuer != issuer
					|| !server
						.code_challenge_methods_supported
						.iter()
						.any(|m| m == "S256")
				{
					return Err(denied());
				}
				let client = discovery.register(&server, callback, "Aidash").await?;
				Ok((server, client))
			})
			.await?;
		row.settings["oauth"] = json!(true);
		row.settings["resource"] = json!(resource);
		row.settings["issuer"] = json!(server.issuer);
		row.settings["client_id"] = json!(client.client_id);
		row.credential_resource = Some(self.manager.connection_resource(row.id));
		let mut url = server.authorization_endpoint;
		url.query_pairs_mut()
			.append_pair("response_type", "code")
			.append_pair("client_id", &client.client_id)
			.append_pair("redirect_uri", callback.as_str())
			.append_pair("resource", &resource);
		if let Some(secret) = client.client_secret {
			let id = Uuid::now_v7();
			let binding = ClientBinding {
				configured_resource: None,
				issuer: server.issuer,
				client_id: client.client_id,
				redirect_uri: Some(callback.to_string()),
			};
			let payload = SecretString::from(serde_json::to_string(
				&json!({"client_secret":secret.expose_secret()}),
			)?);
			let key = self.manager.oauth_client_resource(id);
			self.manager
				.create_oauth_client(outside, tenant, id)
				.await?;
			if let Err(err) = self
				.manager
				.add_client_version(outside, tenant, &key, binding, &payload)
				.await
			{
				self.manager.delete(outside, tenant, &key).await?;
				return Err(err.into());
			}
			row.settings["dynamic_client"] = json!(id);
		}
		Ok(url)
	}
	pub(super) async fn authorize(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		mut row: Connection,
		req: &Request,
	) -> Result<Reply> {
		let tenant = TenantId::from(row.tenant_id);
		let browser = browser(req)?;
		let callback = callback_url()?;
		let state = format!(
			"{tenant}.{}.{}.{}",
			row.id,
			Uuid::new_v4().simple(),
			Uuid::new_v4().simple()
		);
		let verifier = self.verifier(tenant, &state)?;
		let mut url = if let Some(consent) =
			Provider::authorized(&row.provider).and_then(Provider::authorization_url)
		{
			let mut url = Url::parse(consent).map_err(|_| denied())?;
			url.query_pairs_mut()
				.append_pair("callback_url", callback.as_str())
				.append_pair("key_label", &key_label(&row.name));
			row.credential_resource = Some(self.manager.resource(row.id));
			url
		} else {
			self.mcp_authorization(outside, &mut row, &callback).await?
		};
		url.query_pairs_mut()
			.append_pair("state", &state)
			.append_pair("code_challenge_method", "S256")
			.append_pair("code_challenge", &challenge(&verifier));
		row.settings["attempt"] = json!({"state":token_hash(&state.into()),"browser":browser,"redirect":callback.as_str()});
		let resource =
			secrets::resource(tenant, row.credential_resource.clone().ok_or_else(missing)?);
		let saved = self
			.store
			.pool
			.atomic_with(outside, &DatabaseScope::Tenant(tenant.get()), async |tx| {
				administrator(tx, tenant, person).await?;
				resource.add(tx).await?;
				self.insert(tx, &row).await
			})
			.await;
		if let Err(error) = saved {
			if let Some(client) = row.settings.get("dynamic_client") {
				let id = serde_json::from_value(client.clone())?;
				self.manager
					.delete(outside, tenant, &self.manager.oauth_client_resource(id))
					.await?;
			}
			return Err(error);
		}
		let mut response = summary(&row);
		response["authorization_url"] = json!(url.as_str());
		Reply::json(response)
	}

	async fn issue_provider_key(
		&self,
		outside: &mut OutsideTx,
		row: &mut Connection,
		stored: &mut Resource,
		provider: Provider,
		code: &str,
		verifier: &SecretString,
	) -> Result<()> {
		let tenant = row.tenant_id.into();
		let resource = self.manager.resource(row.id);
		if row.credential_resource.as_ref() != Some(&resource) {
			return Err(denied());
		}
		let client = reqwest::Client::builder()
			.redirect(reqwest::redirect::Policy::none())
			.no_proxy()
			.build()?;
		let exchange = OpenRouterAuthorization::new(client);
		let key = outside
			.exclusive(async || exchange.exchange(provider, code, verifier).await)
			.await?;
		let raw = key.expose_secret();
		if !(8..=4096).contains(&raw.len()) || !raw.bytes().all(|b| b.is_ascii_graphic()) {
			return Err(missing());
		}
		let digest = self.digest(tenant, b"aidash-provider-credential-fingerprint-v1\0", raw)?;
		row.settings = json!({"fingerprint":&digest[..16],"last4":&raw[raw.len()-4..],"key_digest":key_digest(&key)});
		self.manager.create(outside, tenant, row.id).await?;
		let pin = self
			.manager
			.add_version(outside, tenant, &resource, &key)
			.await?;
		secrets::pin(stored, number(&pin, &resource)?, Utc::now());
		Ok(())
	}

	pub(super) async fn complete(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		req: &Request,
	) -> Result<Reply> {
		let browser = browser(req)?;
		let callback = callback_url()?;
		let state = req.query.get("state").ok_or(Error::Unauthorized)?;
		let mut parts = state.split('.');
		let tenant: TenantId = parts.next().ok_or(Error::Unauthorized)?.parse()?;
		let id: ConnectionId = parts.next().ok_or(Error::Unauthorized)?.parse()?;
		let code = req
			.query
			.get("code")
			.filter(|v| !v.is_empty())
			.ok_or(Error::Unauthorized)?;
		let scope = DatabaseScope::Tenant(tenant.get());
		let verifier = self.verifier(tenant, state)?;
		let (mut row, mut stored) = self
			.store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				administrator(tx, tenant, person).await?;
				let mut row = connection(tx, tenant, id).await?;
				let attempt = &row.settings["attempt"];
				if row.created_by != Some(person.get())
					|| row.state != "pending"
					|| row.revoked_at.is_some()
					|| row.created_at + Duration::minutes(LIFETIME_MINUTES) <= Utc::now()
					|| attempt["state"] != json!(token_hash(&state.clone().into()))
					|| attempt["browser"] != json!(browser)
					|| attempt["redirect"] != callback.as_str()
					|| req
						.query
						.get("iss")
						.is_some_and(|issuer| row.settings["issuer"] != issuer.as_str())
				{
					return Err(Error::Unauthorized);
				}
				row.settings
					.as_object_mut()
					.ok_or_else(denied)?
					.remove("attempt");
				row.state = "needs_reconnection".into();
				row.revision += 1;
				row.updated_at = Utc::now();
				let resource = row.credential_resource.clone().ok_or_else(missing)?;
				let stored = secrets::stored(tx, tenant, &resource).await?;
				row.put(tx).await?;
				Ok((row, stored))
			})
			.await?;
		let saved: Result<()> = async {
			let resource = row.credential_resource.clone().ok_or_else(missing)?;
			if row.settings["oauth"] == true {
				if resource != self.manager.connection_resource(row.id) {
					return Err(denied());
				}
				let client = row
					.settings
					.get("dynamic_client")
					.map(|client| serde_json::from_value(client.clone()))
					.transpose()?;
				let grant = ExchangeGrant {
					configured: false,
					issuer: string(&row, "issuer")?,
					resource: string(&row, "resource")?,
					client_id: string(&row, "client_id")?,
					client: client.map(|id| ClientSecretRef {
						kind: ClientKind::Dynamic,
						id,
					}),
					redirect_uri: callback.into(),
				};
				self.manager
					.create_connection(outside, tenant, row.id)
					.await?;
				let receipt = self
					.calls()?
					.oauth
					.exchange(tenant, id, grant, code, &verifier)
					.await?;
				apply_receipt(&mut row, &mut stored, receipt, Utc::now())?;
			} else {
				let provider = Provider::credential(&row.provider)?;
				self.issue_provider_key(outside, &mut row, &mut stored, provider, code, &verifier)
					.await?;
			}
			self.store
				.pool
				.atomic_with(outside, &scope, async |tx| {
					administrator(tx, tenant, person).await?;
					let current = connection(tx, tenant, id).await?;
					if current.revision != row.revision
						|| current.revoked_at.is_some()
						|| current.state != "needs_reconnection"
					{
						return Err(conflict());
					}
					stored.put(tx).await?;
					row.state = "active".into();
					row.revision += 1;
					row.updated_at = Utc::now();
					row.put(tx).await
				})
				.await
		}
		.await;
		if let Err(err) = saved {
			let failure = self.finish_cleanup(outside, person, &row).await?;
			return Err(failure.unwrap_or(err));
		}
		let mut reply = Reply::empty(StatusCode::SEE_OTHER);
		reply
			.headers
			.insert("location", HeaderValue::from_static("/"));
		Ok(reply)
	}
}
