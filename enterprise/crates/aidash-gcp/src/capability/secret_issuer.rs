//! Each role mints Workspace Secret capabilities with its own KMS key.
//! The broker can revoke the server and worker independently (ADR 0095).
use aidash_application::{Error, Result, workspace_secrets::SecretCallGrant};
use aidash_capability::{
	TOKEN_TTL_SECS, TokenSigner,
	workspace_secret::{SecretClaims, SecretSubject},
};
use secrecy::SecretString;
use std::{
	sync::Arc,
	time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretIssuerConfiguration {
	pub issuer: String,
	pub audience: String,
	pub kid: String,
}
impl SecretIssuerConfiguration {
	pub fn validate(&self) -> Result<()> {
		if self.issuer.is_empty()
			|| self.issuer.len() > 256
			|| self.audience.is_empty()
			|| self.audience.len() > 64
			|| !self
				.audience
				.bytes()
				.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
			|| self.kid.is_empty()
		{
			return Err(Error::Invalid(
				"invalid Workspace Secret Capability Token issuer configuration".into(),
			));
		}
		Ok(())
	}
}

/// The Workspace that a call is for: that of its Run. Anything else acts for the Tenant.
pub(super) fn calling_workspace(subject: &SecretSubject) -> Option<Uuid> {
	match subject {
		SecretSubject::Run(run) => Some(run.workspace_id),
		SecretSubject::Operation { .. } | SecretSubject::Workbench { .. } => None,
	}
}

pub struct SecretTokenIssuer {
	configuration: SecretIssuerConfiguration,
	signer: Arc<dyn TokenSigner>,
}
impl SecretTokenIssuer {
	pub fn new(
		configuration: SecretIssuerConfiguration,
		signer: Arc<dyn TokenSigner>,
	) -> Result<Self> {
		configuration.validate()?;
		if configuration.kid != signer.kid() {
			return Err(Error::Invalid(
				"the Workspace Secret Capability Token signer does not match its configuration"
					.into(),
			));
		}
		Ok(Self {
			configuration,
			signer,
		})
	}

	pub async fn mint(&self, request: &SecretCallGrant) -> Result<SecretString> {
		let now = SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map_err(|_| {
				Error::Invalid("Workspace Secret Capability Token clock unavailable".into())
			})?
			.as_secs();
		let claims = SecretClaims {
			iss: self.configuration.issuer.clone(),
			aud: self.configuration.audience.clone(),
			iat: now,
			exp: now + TOKEN_TTL_SECS,
			jti: Uuid::new_v4(),
			kid: self.configuration.kid.clone(),
			tenant_id: request.tenant_id,
			workspace_id: calling_workspace(&request.subject),
			secret_id: request.secret,
			version: request.version.clone(),
			destination: request.destination.clone(),
			methods: request.methods.clone(),
			attach: request.attach.clone(),
			sub: request.subject.clone(),
			max_response_bytes: request.max_response_bytes,
		};
		claims.validate().map_err(|_| {
			Error::Invalid("invalid Workspace Secret Capability Token claims".into())
		})?;
		let token = aidash_capability::workspace_secret::mint_secret(&claims, self.signer.as_ref())
			.await
			.map_err(|_| {
				Error::upstream(
					aidash_application::upstream::Service::Cloud,
					"sign token",
					"Workspace Secret Capability Token signing unavailable",
				)
			})?;
		tracing::info!(
			jti = %claims.jti,
			tenant_id = %claims.tenant_id,
			secret_id = %claims.secret_id,
			"Workspace Secret Capability Token minted"
		);
		Ok(token)
	}
}

#[cfg(test)]
mod tests;
