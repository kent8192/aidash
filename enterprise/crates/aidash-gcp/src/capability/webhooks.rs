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
use aidash_domain::{WorkspaceId, duties::events::MAX_EVENT_BYTES, ids::DutyId};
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
	fn resource(&self, duty_id: DutyId) -> String {
		self.store.webhook_resource(duty_id)
	}

	async fn add_version(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		duty_id: DutyId,
		secret: &SecretString,
	) -> Result<String> {
		self.store
			.add_webhook_version(workspace_id, duty_id, secret)
			.await
	}

	async fn disable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		duty_id: DutyId,
		version: &str,
	) -> Result<()> {
		let resource = self.store.webhook_resource(duty_id);
		self.store
			.disable(
				outside,
				workspace_id,
				&format!("{resource}/versions/{version}"),
			)
			.await
	}

	async fn destroy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		duty_id: DutyId,
		version: &str,
	) -> Result<()> {
		let resource = self.store.webhook_resource(duty_id);
		self.store
			.destroy(
				outside,
				workspace_id,
				&format!("{resource}/versions/{version}"),
			)
			.await
	}

	async fn retire_older(
		&self,
		outside: &mut aidash_application::OutsideTx,
		workspace_id: WorkspaceId,
		duty_id: DutyId,
		version: &str,
		previous: Option<&str>,
	) -> Result<()> {
		let pinned = version.parse::<u64>().map_err(|_| unavailable())?;
		if !aidash_capability::connection::version_valid(version)
			|| previous.is_some_and(|v| !v.parse::<u64>().is_ok_and(|prev| prev < pinned))
		{
			return Err(Error::Invalid("invalid webhook version order".into()));
		}
		if let Some(previous) = previous {
			self.disable(outside, workspace_id, duty_id, previous)
				.await?;
		}
		let resource = self.store.webhook_resource(duty_id);
		for version in self
			.store
			.versions(outside, workspace_id, &resource)
			.await?
		{
			let number = version.rsplit('/').next();
			if number != previous
				&& number
					.and_then(|id| id.parse::<u64>().ok())
					.is_some_and(|id| id < pinned)
			{
				self.store.disable(outside, workspace_id, &version).await?;
			}
		}
		Ok(())
	}

	async fn verify(
		&self,
		workspace_id: WorkspaceId,
		duty_id: DutyId,
		version: &str,
		body: &[u8],
		signature: Option<&str>,
	) -> Result<bool> {
		if body.len() > MAX_EVENT_BYTES {
			return Err(Error::Invalid(format!(
				"an event body may be at most {MAX_EVENT_BYTES} bytes"
			)));
		}
		if workspace_id.get().is_nil()
			|| duty_id.get().is_nil()
			|| !aidash_capability::connection::version_valid(version)
		{
			return Err(Error::Invalid("invalid webhook verification scope".into()));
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
			workspace_id: workspace_id.get(),
			duty_id: duty_id.get(),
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
		workspace_id: WorkspaceId,
		duty_id: DutyId,
	) -> Result<()> {
		self.store
			.delete(outside, workspace_id, &self.store.webhook_resource(duty_id))
			.await
	}
}
