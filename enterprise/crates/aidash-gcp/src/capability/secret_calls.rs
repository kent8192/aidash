//! Forward Workspace Secret calls through the broker without reading the value.
use super::secret_issuer::{SecretIssuerConfiguration, SecretTokenIssuer};
use super::{KmsTokenSigner, MetadataTokenSource};
use aidash_application::workspace_secrets::{SecretCallGrant, SecretCalls, SecretRoute};
use aidash_application::{Error, Result};
use aidash_capability::TokenSigner;
use async_trait::async_trait;
use std::sync::Arc;

/// Where the broker receives a forwarded call.
const FORWARD_PATH: &str = "/v1/forward";

pub struct SecretCallsAdapter {
	base: reqwest::Url,
	issuer: SecretTokenIssuer,
}
impl SecretCallsAdapter {
	/// The production adapter: a KMS signer for `configuration.kid`. On the
	/// server role that key is the server's own; on the worker role it is the
	/// worker's existing broker key.
	pub fn new(endpoint: &str, configuration: SecretIssuerConfiguration) -> Result<Self> {
		let signer = Arc::new(
			KmsTokenSigner::new(
				configuration.kid.clone(),
				Arc::new(MetadataTokenSource::new().map_err(|_| {
					Error::Invalid(
						"Workspace Secret broker metadata configuration unavailable".into(),
					)
				})?),
			)
			.map_err(|_| Error::Invalid("invalid Workspace Secret signing key version".into()))?,
		);
		Self::with_signer(endpoint, configuration, signer)
	}
	/// A test seam, and the one constructor the production path uses.
	pub fn with_signer(
		endpoint: &str,
		configuration: SecretIssuerConfiguration,
		signer: Arc<dyn TokenSigner>,
	) -> Result<Self> {
		let base = forward_base(endpoint)?;
		Ok(Self {
			base,
			issuer: SecretTokenIssuer::new(configuration, signer)?,
		})
	}
}

#[async_trait]
impl SecretCalls for SecretCallsAdapter {
	async fn route(&self, grant: SecretCallGrant) -> Result<SecretRoute> {
		let token = self.issuer.mint(&grant).await?;
		Ok(SecretRoute {
			workspace_id: grant.workspace_id,
			base: self.base.clone(),
			token,
		})
	}
}

/// `{endpoint}/v1/forward`. The endpoint is the bare service URI: HTTPS, or
/// HTTP only on a literal loopback address for local runs.
pub(super) fn forward_base(endpoint: &str) -> Result<reqwest::Url> {
	let mut url = broker_base(endpoint)?;
	url.set_path(FORWARD_PATH);
	Ok(url)
}

pub(super) fn broker_base(endpoint: &str) -> Result<reqwest::Url> {
	let endpoint = endpoint.trim_end_matches('/');
	let url = reqwest::Url::parse(endpoint)
		.map_err(|_| Error::Invalid("invalid Workspace Secret broker endpoint URL".into()))?;
	let loopback = url
		.host_str()
		.map(|host| host.trim_start_matches('[').trim_end_matches(']'))
		.and_then(|host| host.parse::<std::net::IpAddr>().ok())
		.is_some_and(|ip| ip.is_loopback());
	if url.scheme() != "https" && !(url.scheme() == "http" && loopback)
		|| url.cannot_be_a_base()
		|| !url.username().is_empty()
		|| url.password().is_some()
		|| url.query().is_some()
		|| url.fragment().is_some()
		|| !matches!(url.path(), "" | "/")
	{
		return Err(Error::Invalid(
			"invalid Workspace Secret broker endpoint URL".into(),
		));
	}
	Ok(url)
}

#[cfg(test)]
mod tests;
