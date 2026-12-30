//! OAuth broker adapters: a write-only server client, and the broker's narrowly
//! scoped Secret Manager reader/version writer. Neither can reach Key Material.
use super::secret_issuer::{SecretIssuerConfiguration, calling_workspace};
use super::{
	AccessTokenSource, KmsTokenSigner, MetadataTokenSource, SecretManagerWorkspaceSecretSource,
	bounded_json,
};
use aidash_application::{
	Error, Result,
	oauth_connections::{ConnectionCalls, ExchangeGrant, Receipt},
	plan_connections::RefreshFailure,
	workspace_secrets::{SecretCall, SecretRoute},
};
use aidash_capability::{
	KeyMaterialError, SignError, TOKEN_TTL_SECS, TokenSigner,
	connection::{ConnectionClaims, ConnectionOperation, ConnectionStore, mint_connection, sealed},
	workspace_secret::{SealedSecretSource, SecretSubject},
};
use aidash_domain::{TenantId, ids::ConnectionId};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::{
	sync::Arc,
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
use zeroize::Zeroizing;

pub struct SecretManagerConnectionStore {
	source: SecretManagerWorkspaceSecretSource,
}
impl SecretManagerConnectionStore {
	/// Derive the OAuth prefix from the same validated environment as -wsec-.
	pub fn new(
		project: &str,
		workspace_prefix: &str,
		tokens: Arc<dyn AccessTokenSource>,
	) -> std::result::Result<Self, SignError> {
		let mut source =
			SecretManagerWorkspaceSecretSource::new(project, workspace_prefix, tokens)?;
		source.resource_prefix = format!(
			"{}oauth-",
			source
				.resource_prefix
				.strip_suffix("wsec-")
				.ok_or(SignError)?
		);
		Ok(Self { source })
	}
}
#[async_trait]
impl ConnectionStore for SecretManagerConnectionStore {
	async fn access(
		&self,
		tenant_id: TenantId,
		resource: &str,
		version: &str,
	) -> std::result::Result<Zeroizing<Vec<u8>>, KeyMaterialError> {
		self.source.access(tenant_id, resource, version).await
	}
	async fn latest(
		&self,
		tenant_id: TenantId,
		resource: &str,
	) -> std::result::Result<(String, Zeroizing<Vec<u8>>), KeyMaterialError> {
		self.source
			.access_version(tenant_id, resource, "latest", true)
			.await
	}
	async fn add_version(
		&self,
		tenant_id: TenantId,
		resource: &str,
		payload: &[u8],
	) -> std::result::Result<String, KeyMaterialError> {
		let id = resource
			.strip_prefix(&self.source.resource_prefix)
			.and_then(|v| Uuid::parse_str(v).ok());
		if id.is_none_or(|v| v.get_version_num() != 7)
			|| !matches!(
				sealed::open(payload),
				Ok(sealed::Payload::Connection { .. })
			) {
			return Err(KeyMaterialError::Unavailable);
		}
		let resource = crate::secret_manager::scoped_resource(tenant_id, resource)
			.ok_or(KeyMaterialError::Unavailable)?;
		let token = self
			.source
			.tokens
			.token()
			.await
			.map_err(|_| KeyMaterialError::StoreUnavailable)?;
		let response = self
			.source
			.client
			.post(format!("{}/{resource}:addVersion", self.source.base))
			.bearer_auth(token.expose_secret())
			.json(&serde_json::json!({"payload":{"data":STANDARD.encode(payload)}}))
			.send()
			.await
			.map_err(|_| KeyMaterialError::StoreUnavailable)?;
		#[derive(Deserialize)]
		struct Added {
			name: String,
		}
		let added: Added = bounded_json(response, 16384)
			.await
			.map_err(|_| KeyMaterialError::StoreUnavailable)?;
		let version = added
			.name
			.strip_prefix(&format!("{resource}/versions/"))
			.filter(|v| super::numeric_version(v))
			.ok_or(KeyMaterialError::StoreUnavailable)?;
		Ok(version.into())
	}
}

pub struct ConnectionCallsAdapter {
	base: reqwest::Url,
	configuration: SecretIssuerConfiguration,
	signer: Arc<dyn TokenSigner>,
	client: reqwest::Client,
}
impl ConnectionCallsAdapter {
	pub fn new(endpoint: &str, configuration: SecretIssuerConfiguration) -> Result<Self> {
		let signer = Arc::new(
			KmsTokenSigner::new(
				configuration.kid.clone(),
				Arc::new(MetadataTokenSource::new().map_err(|_| unavailable())?),
			)
			.map_err(|_| unavailable())?,
		);
		Self::with_signer(endpoint, configuration, signer)
	}
	pub fn with_signer(
		endpoint: &str,
		configuration: SecretIssuerConfiguration,
		signer: Arc<dyn TokenSigner>,
	) -> Result<Self> {
		configuration.validate()?;
		if configuration.kid != signer.kid() {
			return Err(Error::Invalid("OAuth broker signing key mismatch".into()));
		}
		let base = super::secret_calls::broker_base(endpoint)?;
		let client = reqwest::Client::builder()
			.no_proxy()
			.redirect(reqwest::redirect::Policy::none())
			.retry(reqwest::retry::never())
			.timeout(Duration::from_secs(30))
			.build()
			.map_err(|_| unavailable())?;
		Ok(Self {
			base,
			configuration,
			signer,
			client,
		})
	}
	async fn token(
		&self,
		tenant_id: TenantId,
		connection: ConnectionId,
		operation: ConnectionOperation,
	) -> Result<SecretString> {
		let now = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map_err(|_| unavailable())?
			.as_secs();
		let c = ConnectionClaims {
			iss: self.configuration.issuer.clone(),
			aud: self.configuration.audience.clone(),
			iat: now,
			exp: now + TOKEN_TTL_SECS,
			jti: Uuid::new_v4(),
			kid: self.configuration.kid.clone(),
			tenant_id,
			workspace_id: match &operation {
				ConnectionOperation::Forward { sub, .. } => calling_workspace(sub),
				_ => None,
			},
			connection_id: connection.get(),
			operation,
		};
		c.validate()
			.map_err(|_| Error::Invalid("invalid connection claims".into()))?;
		mint_connection(&c, self.signer.as_ref())
			.await
			.map_err(|_| unavailable())
	}
	async fn post(
		&self,
		path: &str,
		tenant_id: TenantId,
		connection: ConnectionId,
		operation: ConnectionOperation,
		body: Option<serde_json::Value>,
	) -> std::result::Result<Option<Receipt>, RefreshFailure> {
		use RefreshFailure::{Ambiguous, Terminal, Unavailable};
		let token = self
			.token(tenant_id, connection, operation)
			.await
			.map_err(Unavailable)?;
		let mut request = self
			.client
			.post(
				self.base
					.join(path)
					.map_err(|_| Unavailable(unavailable()))?,
			)
			.header("x-aidash-secret-call", token.expose_secret());
		if let Some(body) = body {
			request = request.json(&body)
		}
		let response = request.send().await.map_err(|e| {
			let failure = Error::BrokerUnavailable { correlation: None };
			if e.is_connect() || e.is_builder() {
				Unavailable(failure)
			} else {
				Ambiguous(failure)
			}
		})?;
		let correlation = response
			.headers()
			.get("x-aidash-correlation")
			.and_then(|v| v.to_str().ok())
			.map(str::to_owned);
		if let Some(code) = response
			.headers()
			.get("x-aidash-broker-error")
			.and_then(|v| v.to_str().ok())
		{
			tracing::warn!(
				code,
				correlation = correlation.as_deref().unwrap_or(""),
				"OAuth broker refused an operation"
			);
			return Err(match code {
				"connection_required" => Terminal,
				"secret_unavailable" | "secret_destination_refused" => {
					Unavailable(Error::Invalid(code.into()))
				}
				"broker_rejected" => Unavailable(Error::BrokerRejected { correlation }),
				"broker_unavailable" => Unavailable(Error::BrokerUnavailable { correlation }),
				"upstream_unreachable" | "rate_limited" => Unavailable(unavailable()),
				// A lost or unrecognized reply cannot rule out an already rotated grant.
				_ => Ambiguous(Error::BrokerUnavailable { correlation }),
			});
		}
		if !response.status().is_success() {
			return Err(Ambiguous(Error::BrokerUnavailable { correlation }));
		}

		if response.status() == reqwest::StatusCode::NO_CONTENT {
			return Ok(None);
		}
		let receipt: Receipt = bounded_json(response, 65536)
			.await
			.map_err(|_| Ambiguous(unavailable()))?;
		if !aidash_capability::connection::version_valid(&receipt.version) {
			return Err(Ambiguous(unavailable()));
		}
		Ok(Some(receipt))
	}
}
fn call_error(failure: RefreshFailure) -> Error {
	match failure {
		RefreshFailure::Terminal => Error::Invalid("connection_required".into()),
		RefreshFailure::Unavailable(error) | RefreshFailure::Ambiguous(error) => error,
	}
}

fn unavailable() -> Error {
	Error::upstream(
		aidash_application::upstream::Service::Broker,
		"call",
		"connection_unavailable",
	)
}
fn subject(tenant_id: TenantId) -> SecretSubject {
	SecretSubject::Operation {
		operation: Uuid::new_v4(),
		tenant_id,
	}
}
#[async_trait]
impl ConnectionCalls for ConnectionCallsAdapter {
	async fn exchange(
		&self,
		tenant_id: TenantId,
		connection: ConnectionId,
		grant: ExchangeGrant,
		code: &str,
		verifier: &SecretString,
	) -> Result<Receipt> {
		self.post(
			"v1/connections/exchange",
			tenant_id,
			connection,
			ConnectionOperation::Exchange {
				configured: grant.configured,
				issuer: grant.issuer,
				resource: grant.resource,
				client_id: grant.client_id,
				client: grant.client,
				redirect_uri: grant.redirect_uri,
				sub: subject(tenant_id),
			},
			Some(serde_json::json!({"code":code,"verifier":verifier.expose_secret()})),
		)
		.await
		.map_err(call_error)?
		.ok_or_else(unavailable)
	}
	async fn refresh(
		&self,
		tenant_id: TenantId,
		connection: ConnectionId,
		version: &str,
	) -> std::result::Result<Receipt, RefreshFailure> {
		self.post(
			"v1/connections/refresh",
			tenant_id,
			connection,
			ConnectionOperation::Refresh {
				version: version.into(),
				sub: subject(tenant_id),
			},
			None,
		)
		.await?
		.ok_or_else(|| RefreshFailure::Ambiguous(unavailable()))
	}
	async fn revoke(
		&self,
		tenant_id: TenantId,
		connection: ConnectionId,
		version: &str,
	) -> Result<()> {
		self.post(
			"v1/connections/revoke",
			tenant_id,
			connection,
			ConnectionOperation::Revoke {
				version: version.into(),
			},
			None,
		)
		.await
		.map_err(call_error)
		.map(|_| ())
	}
	async fn route(
		&self,
		tenant_id: TenantId,
		connection: ConnectionId,
		version: &str,
		call: SecretCall,
	) -> Result<SecretRoute> {
		let token = self
			.token(
				tenant_id,
				connection,
				ConnectionOperation::Forward {
					version: version.into(),
					destination: call.destination,
					methods: call.methods,
					sub: call.subject,
					max_response_bytes: call.max_response_bytes,
				},
			)
			.await?;
		Ok(SecretRoute {
			tenant_id,
			base: self.base.join("v1/forward").map_err(|_| unavailable())?,
			token,
		})
	}
}

#[cfg(test)]
mod tests;
