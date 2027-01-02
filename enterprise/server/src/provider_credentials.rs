// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Secret Manager is write-only here. Only the brokers can read a pinned version.
mod authority;
mod connections;
mod provider;
#[cfg(test)]
mod tests;

use aidash_gcp::{
	capability::{
		AuditedSigner, KmsTokenSigner, MetadataTokenSource, connections::ConnectionCallsAdapter,
		secret_calls::SecretCallsAdapter, secret_issuer::SecretIssuerConfiguration,
		webhooks::WebhookSecrets,
	},
	secret_manager::SecretManager,
};
use aidash_integrations::inference::CapabilityIssuer;
use aidash_server::{Error, Result, Store};
pub use authority::run_active;
pub use connections::{Calls as TenantCalls, Managed as TenantBroker};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::Value;
use std::{env, sync::Arc};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum StoreConfig {
	SecretManager {
		byok_project_id: String,
		environment_id: String,
	},
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Broker {
	endpoint: String,
	issuer: String,
	audience: String,
	kid: String,
	/// The account that the broker runs as. It asks the server in this name.
	service_account: String,
}

impl Broker {
	/// Tokens for the Credential Broker, which `signing` signs. The Worker's are for Runs, and the
	/// server's for the Tenant Configurator.
	fn provider(
		&self,
		signing: &Self,
		project: &str,
		environment: &str,
	) -> Result<CapabilityIssuer> {
		if self.audience != environment {
			return Err(Error::Invalid(
				"Credential Broker audience must match the configured Secret Store environment"
					.into(),
			));
		}
		let tokens = Arc::new(MetadataTokenSource::new().map_err(|_| {
			Error::Invalid("Capability Token metadata configuration unavailable".into())
		})?);
		let signer = Arc::new(
			KmsTokenSigner::new(signing.kid.clone(), tokens)
				.map_err(|_| Error::Invalid("invalid Capability Token KMS key version".into()))?,
		);
		Ok(CapabilityIssuer::new(
			self.endpoint.clone(),
			signing.issuer.clone(),
			self.audience.clone(),
			project.to_owned(),
			Arc::new(AuditedSigner(signer)),
		)?)
	}

	// The worker uses its own signing key with the Tenant Secret broker's audience.
	fn signing(&self, worker: bool, provider: Option<&Self>) -> Result<SecretIssuerConfiguration> {
		let source = if worker {
			provider.ok_or_else(|| {
				Error::Invalid(
					"the worker needs its Credential Broker key to sign Tenant Secret calls".into(),
				)
			})?
		} else {
			self
		};
		let config = SecretIssuerConfiguration {
			issuer: source.issuer.clone(),
			audience: self.audience.clone(),
			kid: source.kid.clone(),
		};
		config.validate()?;
		Ok(config)
	}
}

struct Cloud {
	manager: SecretManager,
	issuer: Option<CapabilityIssuer>,
	calls: Option<connections::Calls>,
	webhooks: Option<WebhookSecrets>,
	/// The service accounts of the brokers.
	callers: Vec<String>,
}

fn cloud(config: &Value, worker: bool) -> Result<Option<Cloud>> {
	// A misspelt broker would otherwise be no broker.
	let known = ["fingerprint_key", "store", "broker", "tenant_secret_broker"];
	let mut keys = config.as_object().into_iter().flat_map(|map| map.keys());
	if let Some(key) = keys.find(|key| !known.contains(&key.as_str())) {
		return Err(Error::Invalid(format!(
			"unknown provider_credentials setting `{key}`"
		)));
	}
	let store = &config["store"];
	let provider = &config["broker"];
	let tenant = &config["tenant_secret_broker"];
	if store.is_null() || store["kind"] == "postgres" {
		if !provider.is_null() || !tenant.is_null() {
			return Err(Error::Invalid(
				"Cloud brokers require a Secret Manager store".into(),
			));
		}
		return Ok(None);
	}
	let StoreConfig::SecretManager {
		byok_project_id: project,
		environment_id: environment,
	} = serde_json::from_value(store.clone())
		.map_err(|e| Error::Invalid(format!("invalid Secret Store: {e}")))?;
	let manager = SecretManager::new(project.clone(), environment.clone())?;
	let provider: Option<Broker> = serde_json::from_value(provider.clone())
		.map_err(|e| Error::Invalid(format!("invalid Credential Broker: {e}")))?;
	let tenant: Option<Broker> = serde_json::from_value(tenant.clone())
		.map_err(|e| Error::Invalid(format!("invalid Tenant Secret Broker: {e}")))?;
	let callers = [&provider, &tenant]
		.into_iter()
		.flatten()
		.map(|broker| broker.service_account.clone())
		.collect();
	let issuer = if let Some(broker) = &provider {
		// Checked in either process, so that a mistake shows wherever it is made.
		let of_the_worker = broker.provider(broker, &project, &environment)?;
		if worker {
			Some(of_the_worker)
		} else {
			tenant
				.as_ref()
				.map(|server| broker.provider(server, &project, &environment))
				.transpose()?
				.map(CapabilityIssuer::for_configurator)
		}
	} else {
		None
	};
	let mut webhooks = None;
	let calls = if let Some(tenant) = tenant {
		let signing = tenant.signing(worker, provider.as_ref())?;
		if signing.audience == environment {
			return Err(Error::Invalid(
				"Tenant Secrets require a distinct broker audience".into(),
			));
		}
		let secrets = SecretCallsAdapter::new(&tenant.endpoint, signing.clone())?;
		let oauth = ConnectionCallsAdapter::new(&tenant.endpoint, signing.clone())?;
		if !worker {
			webhooks = Some(WebhookSecrets::new(
				SecretManager::new(project, environment)?,
				&tenant.endpoint,
				signing,
			)?);
		}
		Some(connections::Calls {
			secrets: Arc::new(secrets),
			oauth: Arc::new(oauth),
		})
	} else {
		None
	};
	Ok(Some(Cloud {
		manager,
		issuer,
		calls,
		webhooks,
		callers,
	}))
}

fn fingerprint_key(config: &Value) -> Result<Option<SecretString>> {
	let key = &config["fingerprint_key"];
	let value = if key.is_null() {
		env::var("AIDASH_PROVIDER_FINGERPRINT_KEY").ok()
	} else if let Some(file) = key["file"].as_str() {
		std::fs::read_to_string(file).ok()
	} else {
		key["env"].as_str().and_then(|name| env::var(name).ok())
	};
	let value = value.map(|v| SecretString::from(v.trim_end().to_owned()));
	if (!key.is_null() && value.is_none())
		|| value.as_ref().is_some_and(|v| v.expose_secret().len() < 32)
	{
		return Err(Error::Invalid(
			"missing or invalid credential fingerprint key".into(),
		));
	}
	Ok(value)
}

pub fn configure(store: &mut Store, command: &str) -> Result<()> {
	let worker = command == "worker";
	let Some(path) = env::var_os("AIDASH_PROVIDER_CREDENTIAL_SETTINGS") else {
		return Ok(());
	};
	let bytes = std::fs::read(path)
		.map_err(|_| Error::Unavailable("Missing credential settings".into()))?;
	let settings: Value = serde_json::from_slice(&bytes)?;
	let config = settings
		.get("provider_credentials")
		.filter(|value| value.is_object())
		.ok_or_else(|| Error::Invalid("missing provider_credentials settings".into()))?;
	let Some(cloud) = cloud(config, worker)? else {
		return Ok(());
	};
	let key = fingerprint_key(config)?;
	// The other processes answer no broker, and may know the server by an inner address only.
	if matches!(command, "server" | "serve") && !cloud.callers.is_empty() {
		authority::admit(
			&env::var("AIDASH_ENDPOINT").unwrap_or_default(),
			cloud.callers,
		)?;
	}
	if let Some(issuer) = cloud.issuer {
		let repository = Arc::new(provider::Connections(store.clone()));
		if worker {
			aidash_server::worker::install_credential_broker(issuer, repository)?;
		} else {
			let broker = aidash_server::worker::brokered(issuer, repository)?;
			store.configurator_broker = Some(Arc::new(broker));
		}
	}
	if let Some(webhooks) = cloud.webhooks {
		store.webhook_secrets = Some(Arc::new(webhooks));
	}
	store.connection_broker = Some(Arc::new(TenantBroker::new(
		store,
		Arc::new(cloud.manager),
		cloud.calls,
		key,
	)?));
	Ok(())
}
