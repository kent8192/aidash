//! Workspace authentication, credentials and owner-managed connections.
mod connections;
mod crypto;
mod exchanges;
mod login;
mod plan;
#[cfg(test)]
mod tests;

use crate::{
	Error, Result, Store,
	database::scope::DatabaseScope::{self, Global},
	http::{Actor, Reply, Request},
};
use aidash_application::{self as app, OutsideTx};
use aidash_domain::{
	WorkspaceId,
	ids::{ConnectionId, IdentityId},
};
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

pub(crate) use connections::{
	credential, handle, load, read as read_secret, resource as secret_resource, save,
	write as write_secret,
};
pub(crate) use crypto::{open, seal};
pub(crate) use login::{auth, authenticate};
pub(crate) use plan::{plan_access, retire_plan};

#[derive(Clone, Default)]
pub(crate) struct Config {
	login: Option<Arc<login::Oidc>>,
	keys: Arc<Vec<crypto::Key>>,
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
	let mut keys = Vec::new();
	let mut fingerprint_key = env::var("AIDASH_PROVIDER_FINGERPRINT_KEY")
		.ok()
		.map(SecretString::from);
	if let Some(path) = env::var_os("AIDASH_PROVIDER_CREDENTIAL_SETTINGS") {
		let bytes = std::fs::read(path)
			.map_err(|_| Error::Unavailable("Missing credential settings".into()))?;
		let config: Value = serde_json::from_slice(&bytes)?;
		let config = &config["provider_credentials"];
		if !config["fingerprint_key"].is_null() {
			fingerprint_key = Some(configured_secret(&config["fingerprint_key"])?);
		}
		let store = &config["store"];
		if !store.is_null() {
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
	store.identity.fingerprint_key = fingerprint_key;
	store.identity.keys = Arc::new(keys);
	crypto::register(store, outside).await
}

#[cfg(test)]
pub(crate) async fn configure_test(store: &mut Store, outside: &mut OutsideTx) -> Result<()> {
	store.identity.keys = Arc::new(vec![crypto::Key::parse(&"11".repeat(32).into())?]);
	crypto::register(store, outside).await
}

/// A distribution may own the entire connection and named-secret lifecycle.
/// The broker maintains the non-secret WorkspaceConnection projection in the
/// Workspace database. It must recheck the Owner on writes, including during
/// a callback or retirement. No broker operation falls through to local keys.
#[async_trait]
pub trait ConnectionBroker: Send + Sync {
	/// Authenticated Workspace HTTP operation on connections or secrets.
	async fn manage(
		&self,
		outside: &mut OutsideTx,
		person: IdentityId,
		workspace: WorkspaceId,
		path: &[&str],
		request: &Request,
	) -> Result<Reply>;
	/// Bind the callback to the original grant, Workspace and browser.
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
		workspace: WorkspaceId,
		connection: ConnectionId,
		destination: &str,
	) -> app::Result<SecretString>;
	/// Idempotently disable and erase every remote grant before local deletion.
	async fn retire(
		&self,
		outside: &mut OutsideTx,
		workspace: WorkspaceId,
		owner: IdentityId,
	) -> Result<()>;
}

pub(crate) async fn retire_connections(
	store: &Store,
	outside: &mut OutsideTx,
	ws: WorkspaceId,
	owner: IdentityId,
) -> Result<()> {
	if let Some(broker) = &store.connection_broker {
		broker.retire(outside, ws, owner).await?;
	}
	Ok(())
}
