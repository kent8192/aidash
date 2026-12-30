// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! The model that a Deployment gives to every Tenant Configurator and pays for.
//!
//! With a Credential Broker this server cannot read the key of a Tenant, and a Capability Token
//! names a Workspace, which a Configurator does not have. So the operator brings a model and a key.
//! `AIDASH_CONFIGURATOR_MODEL` is JSON: `{"label": "...", "definition": <model definition>}`.
//! `AIDASH_CONFIGURATOR_MODEL_KEY` is the key for its provider. Neither one set means no model.
use aidash_application::{
	self as app, OutsideTx,
	configurator::SystemModel,
	provider_access::{Access, Context, ProviderAccess, Source},
};
use aidash_domain::{ForbiddenReason, model::ModelConfig, provider_credentials::validate_grants};
use aidash_server::{Error, Result, bootstrap::build::DeploymentModel};
use async_trait::async_trait;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::{env, sync::Arc};
use uuid::Uuid;

const MODEL: &str = "AIDASH_CONFIGURATOR_MODEL";
const KEY: &str = "AIDASH_CONFIGURATOR_MODEL_KEY";
/// Sessions keep the engine they chose, so every replica and release uses the same ID.
const ID: Uuid = Uuid::from_u128(0x8f0d_6c52_3b1e_4a77_9c40_a1da_5bc0_0f16);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
	label: String,
	definition: ModelConfig,
}

/// Lends the operator's key to calls of the operator's model, and to nothing else.
struct Lent {
	endpoint: String,
	provider: String,
	key: SecretString,
}

impl Lent {
	fn admit(&self, context: &Context, endpoint: &str, source: &Source) -> app::Result<()> {
		let own = matches!(source, Source::Tenant { provider } if *provider == self.provider);
		if own
			&& endpoint == self.endpoint
			&& context.workspace_id.is_none()
			&& context.run.is_none()
			&& context.provider_credential_id.is_none()
		{
			return Ok(());
		}
		Err(app::Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	}
}

#[async_trait]
impl ProviderAccess for Lent {
	async fn check(
		&self,
		_: &mut OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> app::Result<()> {
		self.admit(context, endpoint, source)
	}

	async fn resolve(
		&self,
		_: &mut OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> app::Result<Access> {
		self.admit(context, endpoint, source)?;
		Ok(Access {
			endpoint: self.endpoint.clone(),
			bearer: self.key.clone(),
			keyless: None,
		})
	}
}

pub(crate) fn from_env() -> Result<Option<DeploymentModel>> {
	parse(env::var(MODEL).ok(), env::var(KEY).ok().map(Into::into))
}

fn parse(settings: Option<String>, key: Option<SecretString>) -> Result<Option<DeploymentModel>> {
	let (settings, key) = match (settings, key) {
		(None, None) => return Ok(None),
		(Some(settings), Some(key)) if !key.expose_secret().trim().is_empty() => (settings, key),
		_ => return Err(Error::Invalid(format!("{MODEL} and {KEY} go together"))),
	};
	let Settings { label, definition } = serde_json::from_str(&settings)
		.map_err(|error| Error::Invalid(format!("invalid {MODEL}: {error}")))?;
	if label.trim().is_empty() {
		return Err(Error::Invalid(format!("{MODEL} needs a label")));
	}
	let provider = definition
		.provider_credential
		.clone()
		.ok_or_else(|| Error::Invalid(format!("{MODEL} needs a provider_credential")))?;
	validate_grants(
		&definition.endpoint,
		&definition.provider,
		Some(&provider),
		definition.plan_connection.as_deref(),
	)?;
	definition.validate_provider_route_structure()?;
	definition.validate_model_variant()?;
	definition.validate_wire_api()?;
	let access = Arc::new(Lent {
		endpoint: definition.endpoint.clone(),
		provider,
		key: key.expose_secret().trim().to_owned().into(),
	});
	Ok(Some(DeploymentModel {
		model: SystemModel {
			id: ID,
			label,
			definition,
		},
		access,
	}))
}

#[cfg(test)]
mod tests;
