//! Sign-in, credentials and the Connections of a Tenant.
mod connections;
pub(crate) mod crypto;
mod exchanges;
mod login;
pub mod mcp_oauth;
pub mod mcp_token;
mod plan;
#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::{BrokeredAnthropic, People, TestBroker};

use crate::{
	Error, Result, Store,
	database::scope::DatabaseScope::Global,
	http::{Actor, Reply, Request},
};
use aidash_application::{
	self as app, OutsideTx,
	provider_access::Access,
	workspace_secrets::{SecretCall, SecretRoute, endpoint_destination},
};
use aidash_capability::{RunSubject, workspace_secret::SecretSubject};
use aidash_domain::{
	ForbiddenReason, TenantId,
	ids::{ConnectionId, IdentityId},
	provider_credentials::Provider,
};
use aidash_integrations::egress::ModelApi;
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use http::{HeaderValue, StatusCode};
use reinhardt::db::orm::{AtomicTransaction, Model};
use reqwest::Url;
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{env, sync::Arc};
use uuid::Uuid;

pub use connections::destination as connection_destination;
pub(crate) use connections::{
	LOCAL_CREDENTIAL, add_version as add_secret_version, credential, find_resource as find_secret,
	handle, purge as purge_credential, read as read_secret, read_version as read_secret_version,
	resource as secret_resource, summary as connection_summary, write as write_secret,
};
pub(crate) use crypto::{open, seal};
pub(crate) use login::auth;
pub use login::{
	authenticate, begin_browser_login, browser_session, check_identity_status, public_origin,
};
pub(crate) use login::{runnable_harnesses_for, subscription_harnesses_for};
pub(crate) use plan::{configurator_plan, plan_access, retire_plan};

#[derive(Clone, Default)]
pub(crate) struct Config {
	login: Option<Arc<login::Oidc>>,
	keys: Arc<Vec<crypto::Key>>,
	managed_signing: Option<Arc<zeroize::Zeroizing<[u8; 32]>>>,
	managed_operator: Option<Arc<aidash_integrations::provider_credentials::CredentialKey>>,
	gateway_transit: Option<Arc<aidash_integrations::provider_credentials::CredentialKey>>,
	fingerprint_key: Option<SecretString>,
}

fn configured_secret(value: &Value) -> Result<SecretString> {
	let raw = if let Some(file) = value.get("file").and_then(Value::as_str) {
		std::fs::read_to_string(file).ok()
	} else {
		value
			.get("env")
			.and_then(Value::as_str)
			.and_then(|name| env::var(name).ok())
	}
	.ok_or_else(|| Error::Unavailable("Missing Secret Store key".into()))?;
	Ok(raw.trim_end().to_owned().into())
}

pub(crate) async fn configure(store: &mut Store, outside: &mut OutsideTx) -> Result<()> {
	store.identity.login = login::from_env()?.map(Arc::new);
	let fingerprint_key = env::var("AIDASH_PROVIDER_FINGERPRINT_KEY")
		.ok()
		.map(|key| SecretString::from(key.trim_end().to_owned()));
	let config = if let Some(path) = env::var_os("AIDASH_PROVIDER_CREDENTIAL_SETTINGS") {
		let bytes = tokio::fs::read(path)
			.await
			.map_err(|_| Error::Unavailable("Missing credential settings".into()))?;
		Some(serde_json::from_slice::<Value>(&bytes)?)
	} else {
		None
	};
	configure_store(
		store,
		config.as_ref().map(|v| &v["provider_credentials"]),
		fingerprint_key,
	)?;
	crypto::register(store, outside).await
}

fn configure_store(
	store: &mut Store,
	config: Option<&Value>,
	mut fingerprint_key: Option<SecretString>,
) -> Result<()> {
	let mut keys = Vec::new();
	let managed = store.connection_broker.is_some();
	if managed != config.is_some_and(|c| c["store"]["kind"] == "secret_manager") {
		return Err(app::Error::ConnectionStoreUnavailable.into());
	}
	if let Some(config) = config {
		if !config["fingerprint_key"].is_null() {
			fingerprint_key = Some(configured_secret(&config["fingerprint_key"])?);
		}
		let store = &config["store"];
		if !managed && !store.is_null() {
			if store["kind"] != "postgres" {
				return Err(app::Error::ConnectionStoreUnavailable.into());
			}
			keys.push(crypto::Key::parse(&configured_secret(
				&store["master_key"],
			)?)?);
			if let Some(old) = store["retired_master_keys"].as_array() {
				for key in old {
					keys.push(crypto::Key::parse(&configured_secret(key)?)?);
				}
			}
		}
	} else if let Ok(value) = env::var("AIDASH_PROVIDER_STORE_MASTER_KEY") {
		keys.push(crypto::Key::parse(&value.into())?);
		if let Ok(value) = env::var("AIDASH_PROVIDER_STORE_MASTER_KEY_OLD") {
			keys.push(crypto::Key::parse(&value.into())?);
		}
	}
	if fingerprint_key
		.as_ref()
		.is_some_and(|k| k.expose_secret().len() < 32)
	{
		return Err(Error::Invalid(
			"Credential fingerprint key needs at least 32 bytes".into(),
		));
	}
	// Derive shared Run/gateway signing and ephemeral gateway transit keys from
	// `fingerprint_key` whenever present so a standalone `egress-gateway` in SelfHosted
	// PostgreSQL Store mode can sign `service_proof` and open transit OAuth tokens without
	// ever holding `AIDASH_PROVIDER_STORE_MASTER_KEY` (ADR 0295 H1).
	store.identity.managed_signing = fingerprint_key.as_ref().map(crypto::managed_signing_key);
	store.identity.managed_operator = fingerprint_key
		.as_ref()
		.filter(|_| managed)
		.map(crypto::managed_operator_key);
	store.identity.gateway_transit = fingerprint_key.as_ref().map(crypto::gateway_transit_key);
	store.identity.fingerprint_key = fingerprint_key;
	store.identity.keys = Arc::new(keys);
	Ok(())
}

#[cfg(test)]
pub(crate) fn configure_store_for_test(
	store: &mut Store,
	config: Option<&Value>,
	fingerprint_key: Option<SecretString>,
) -> Result<()> {
	configure_store(store, config, fingerprint_key)
}

#[cfg(test)]
pub(crate) async fn configure_test(store: &mut Store, outside: &mut OutsideTx) -> Result<()> {
	store.identity.keys = Arc::new(vec![crypto::Key::parse(&"11".repeat(32).into())?]);
	crypto::register(store, outside).await
}

/// A distribution may own the entire connection and named-secret lifecycle.
/// The broker maintains the non-secret Connections of the Tenant in the
/// database. It must recheck the administrator on writes, including during
/// a callback or retirement. No broker operation falls through to local keys.
#[async_trait]
pub trait ConnectionBroker: Send + Sync {
	/// Authenticated Tenant HTTP operation on connections or secrets.
	async fn manage(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		tenant: TenantId,
		path: &[&str],
		request: &Request,
	) -> Result<Reply>;
	/// Bind the callback to the original grant, Tenant and browser.
	async fn callback(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		request: &Request,
	) -> Result<Reply>;
	/// Resolve for a previously admitted call and only its exact destination.
	async fn credential(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		connection: ConnectionId,
		destination: &str,
	) -> app::Result<SecretString>;
	/// Authorize the broker to attach a credential to one admitted call.
	async fn forward(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		connection: ConnectionId,
		call: SecretCall,
	) -> app::Result<SecretRoute>;
	/// Idempotently disable and erase every remote grant before local deletion.
	async fn retire(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		owner: IdentityId,
	) -> Result<()>;
}

pub(crate) fn run_subject(
	tenant_id: TenantId,
	auth: aidash_domain::RunAuthority,
	call: Uuid,
) -> SecretSubject {
	SecretSubject::Run(RunSubject {
		tenant_id,
		workspace_id: auth.workspace_id.get(),
		task_id: auth.task_id.get(),
		run_id: auth.run_id.get(),
		execution_generation: auth.generation.get(),
		call,
	})
}

pub(crate) async fn forward(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	connection: ConnectionId,
	call: SecretCall,
) -> app::Result<SecretRoute> {
	call.check_tenant(tenant)?;
	let broker = store
		.connection_broker
		.as_ref()
		.ok_or(app::Error::ConnectionStoreUnavailable)?;
	let route = broker.forward(outside, tenant, connection, call).await?;
	if route.tenant_id != tenant || route.token.expose_secret().is_empty() {
		return Err(app::Error::ConnectionStoreUnavailable);
	}
	Ok(route)
}

/// How one model call spends the key that a person gave to `connection`: with the key itself, or
/// through the broker that keeps it and adds it to the call. `subject` names the call to that
/// broker. Whether the call may leave at all is for the caller to check.
pub async fn model_access(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	connection: ConnectionId,
	provider: &str,
	endpoint: &str,
	subject: SecretSubject,
) -> app::Result<Access> {
	let refused = || app::Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged);
	let url = Url::parse(endpoint).map_err(|_| refused())?;
	if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
		return Err(refused());
	}
	if store.connection_broker.is_some()
		&& let Some(api) = Provider::credential(provider).ok().and_then(ModelApi::of)
	{
		let call = SecretCall {
			destination: endpoint_destination(&format!("{}/", endpoint.trim_end_matches('/')))?,
			methods: vec!["POST".into()],
			attach: api.attach(),
			subject,
			max_response_bytes: None,
		};
		let route = forward(store, outside, tenant, connection, call).await?;
		return Ok(Access::forwarded(route));
	}
	let destination = url.host_str().ok_or_else(refused)?;
	let (host, key) = credential(store, outside, tenant, connection, destination).await?;
	if host != destination {
		return Err(refused());
	}
	Ok(Access::direct(endpoint.to_owned(), key))
}

pub(crate) async fn retire_connections(
	store: &Store,
	outside: &mut OutsideTx,
	tenant: TenantId,
	owner: IdentityId,
) -> Result<()> {
	if let Some(broker) = &store.connection_broker {
		broker.retire(outside, tenant, owner).await?;
	}
	Ok(())
}
