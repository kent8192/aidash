//! Outbound verification calls and write-only Secret Manager lifecycle for Duties.
use super::{
	KmsTokenSigner, MetadataTokenSource, secret_calls::broker_base,
	secret_issuer::SecretIssuerConfiguration,
};
use crate::secret_manager::SecretManager;
use aidash_application::{
	Error, Result, duties::ManagedWebhookSecrets, provider_credentials::Store,
};
use aidash_capability::{TOKEN_TTL_SECS, TokenSigner, webhook};
use aidash_domain::duties::events::MAX_EVENT_BYTES;
use secrecy::{ExposeSecret, SecretString};
use std::{
	sync::Arc,
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub struct WebhookSecrets {
	store: SecretManager,
	endpoint: reqwest::Url,
	client: reqwest::Client,
	configuration: SecretIssuerConfiguration,
	signer: Arc<dyn TokenSigner>,
}

impl WebhookSecrets {
	pub fn new(
		store: SecretManager,
		endpoint: &str,
		configuration: SecretIssuerConfiguration,
	) -> Result<Self> {
		let tokens = Arc::new(MetadataTokenSource::new().map_err(|_| unavailable())?);
		let signer = Arc::new(
			KmsTokenSigner::new(configuration.kid.clone(), tokens).map_err(|_| {
				Error::Invalid("invalid webhook verification signing key version".into())
			})?,
		);
		Self::with_signer(store, endpoint, configuration, signer)
	}

	pub(crate) fn with_signer(
		store: SecretManager,
		endpoint: &str,
		configuration: SecretIssuerConfiguration,
		signer: Arc<dyn TokenSigner>,
	) -> Result<Self> {
		configuration.validate()?;
		if signer.kid() != configuration.kid {
			return Err(Error::Invalid(
				"webhook verification signer does not match its configuration".into(),
			));
		}
		let mut endpoint = broker_base(endpoint)?;
		endpoint.set_path(webhook::VERIFY_PATH);
		let client = reqwest::Client::builder()
			.no_proxy()
			.redirect(reqwest::redirect::Policy::none())
			.connect_timeout(Duration::from_secs(3))
			.timeout(Duration::from_secs(10))
			.build()
			.map_err(|_| unavailable())?;
		Ok(Self {
			store,
			endpoint,
			client,
			configuration,
			signer,
		})
	}
}

fn unavailable() -> Error {
	Error::Unavailable("Duty webhook verification is unavailable".into())
}

#[async_trait::async_trait]
impl ManagedWebhookSecrets for WebhookSecrets {
	fn resource(&self, trigger: Uuid) -> String {
		self.store.webhook_resource(trigger)
	}

	async fn add_version(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		secret: &SecretString,
	) -> Result<String> {
		self.store
			.add_webhook_version(tenant, trigger, secret)
			.await
	}

	async fn disable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		version: &str,
	) -> Result<()> {
		let resource = self.store.webhook_resource(trigger);
		self.store
			.disable(outside, tenant, &format!("{resource}/versions/{version}"))
			.await
	}

	async fn destroy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		version: &str,
	) -> Result<()> {
		let resource = self.store.webhook_resource(trigger);
		self.store
			.destroy(outside, tenant, &format!("{resource}/versions/{version}"))
			.await
	}

	async fn retire_older(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
		version: &str,
		previous: Option<&str>,
	) -> Result<()> {
		let pinned = version.parse::<u64>().map_err(|_| unavailable())?;
		if let Some(previous) = previous {
			self.disable(outside, tenant, trigger, previous).await?;
		}
		let resource = self.store.webhook_resource(trigger);
		for version in self.store.versions(outside, tenant, &resource).await? {
			let number = version.rsplit('/').next();
			if number != previous
				&& number
					.and_then(|id| id.parse::<u64>().ok())
					.is_some_and(|id| id < pinned)
			{
				self.store.disable(outside, tenant, &version).await?;
			}
		}
		Ok(())
	}

	async fn verify(
		&self,
		tenant: &str,
		trigger: Uuid,
		version: &str,
		body: &[u8],
		signature: Option<&str>,
	) -> Result<bool> {
		if body.len() > MAX_EVENT_BYTES {
			return Err(Error::Invalid(format!(
				"an event body may be at most {MAX_EVENT_BYTES} bytes"
			)));
		}
		let now = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map_err(|_| unavailable())?
			.as_secs();
		let claims = webhook::Claims {
			iss: self.configuration.issuer.clone(),
			aud: webhook::audience(&self.configuration.audience),
			iat: now,
			exp: now + TOKEN_TTL_SECS,
			jti: Uuid::new_v4(),
			kid: self.configuration.kid.clone(),
			tenant: tenant.to_owned(),
			trigger,
			version: version.to_owned(),
		};
		let token = webhook::mint(&claims, self.signer.as_ref())
			.await
			.map_err(|_| unavailable())?;
		let mut request = self
			.client
			.post(self.endpoint.clone())
			.header(webhook::TOKEN_HEADER, token.expose_secret())
			.body(body.to_vec());
		if let Some(signature) = signature {
			request = request.header(webhook::SIGNATURE_HEADER, signature);
		}
		let response = request.send().await.map_err(|_| unavailable())?;
		if response.status() != reqwest::StatusCode::OK {
			return Err(unavailable());
		}
		#[derive(serde::Deserialize)]
		struct Verification {
			valid: bool,
		}
		let result: Verification = aidash_integrations::response::json(response, 64)
			.await
			.map_err(|_| unavailable())?;
		Ok(result.valid)
	}

	async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		trigger: Uuid,
	) -> Result<()> {
		self.store
			.delete(outside, tenant, &self.store.webhook_resource(trigger))
			.await
	}
}
