//! All NATS users authenticate with the current Workload Certificate.
use crate::{Error, Result};
use async_nats::{Client, ConnectOptions};
use std::{sync::Arc, time::Duration};
use x509_parser::prelude::*;

use crate::workload_certificate::directory as material;

fn verified_address(url: &str) -> Result<()> {
	let invalid =
		|| Error::Invalid("NATS requires a verified TLS address without credentials".into());
	let address = reqwest::Url::parse(url).map_err(|_| invalid())?;
	if address.scheme() != "tls"
		|| address.host_str().is_none()
		|| !address.username().is_empty()
		|| address.password().is_some()
		|| address.query().is_some()
		|| address.fragment().is_some()
		|| !matches!(address.path(), "" | "/")
	{
		return Err(invalid());
	}
	Ok(())
}

pub fn options(url: &str, options: ConnectOptions) -> Result<(String, ConnectOptions)> {
	verified_address(url)?;
	crate::workload_certificate::current()?;
	let dir = material();
	Ok((
		url.to_owned(),
		options
			.require_tls(true)
			.ignore_discovered_servers()
			.add_root_certificates(dir.join("ca.pem"))
			.add_client_certificate(dir.join("tls.crt"), dir.join("tls.key")),
	))
}

/// Ask the broker which user it mapped before exposing the connection to a caller.
pub async fn verify(client: &Client) -> Result<()> {
	let denied = || Error::Invalid("NATS did not authenticate the Workload Certificate".into());
	if !client.server_info().tls_required || !client.server_info().auth_required {
		return Err(denied());
	}
	let pem = tokio::fs::read(material().join("tls.crt"))
		.await
		.map_err(|_| denied())?;
	let (_, pem) = parse_x509_pem(&pem).map_err(|_| denied())?;
	let cert = pem.parse_x509().map_err(|_| denied())?;
	let san = cert
		.subject_alternative_name()
		.map_err(|_| denied())?
		.ok_or_else(denied)?;
	let [GeneralName::DNSName(name)] = san.value.general_names.as_slice() else {
		return Err(denied());
	};
	let name = name.to_string();
	let reply = tokio::time::timeout(
		Duration::from_secs(2),
		client.request("$SYS.REQ.USER.INFO", Default::default()),
	)
	.await
	.map_err(|_| denied())?
	.map_err(|_| denied())?;
	let info: serde_json::Value = serde_json::from_slice(&reply.payload).map_err(|_| denied())?;
	if info.pointer("/data/user").and_then(|v| v.as_str()) != Some(name.as_str()) {
		return Err(denied());
	}
	Ok(())
}

pub fn connection_lifetime() -> Duration {
	Duration::from_secs(40 * 60 + (uuid::Uuid::new_v4().as_u128() % 901) as u64)
}

/// Stop the maintenance task when the last owner of its transport goes away.
#[derive(Clone)]
pub(super) struct Lifetime(#[allow(dead_code)] Arc<Timer>);
struct Timer(tokio::task::JoinHandle<()>);
impl Drop for Timer {
	fn drop(&mut self) {
		self.0.abort();
	}
}
impl Lifetime {
	pub(super) fn reconnect(client: Client) -> Self {
		Self(Arc::new(Timer(tokio::spawn(async move {
			loop {
				tokio::time::sleep(connection_lifetime()).await;
				if client.force_reconnect().await.is_err() {
					break;
				}
			}
		}))))
	}
}

#[cfg(test)]
mod tests;
