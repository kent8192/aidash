//! All NATS users authenticate with the current Workload Certificate.
use crate::{Error, Result};
use async_nats::{Client, ConnectOptions};
use std::{sync::Arc, time::Duration};
use x509_parser::prelude::*;

use crate::workload_certificate::directory as material;

fn verified_address(url: &str) -> Result<(reqwest::Url, std::path::PathBuf)> {
	let invalid =
		|| Error::Invalid("NATS requires a verified TLS address without credentials".into());
	let mut address = reqwest::Url::parse(url).map_err(|_| invalid())?;
	if address.scheme() != "tls"
		|| address.host_str().is_none()
		|| !address.username().is_empty()
		|| address.password().is_some()
		|| address.fragment().is_some()
		|| !matches!(address.path(), "" | "/")
	{
		return Err(invalid());
	}
	let dir = match address.query_pairs().collect::<Vec<_>>().as_slice() {
		[] => material(),
		[(key, path)]
			if key == "workload_dir" && std::path::Path::new(path.as_ref()).is_absolute() =>
		{
			std::path::PathBuf::from(path.as_ref())
		}
		_ => return Err(invalid()),
	};
	address.set_query(None);
	Ok((address, dir))
}

/// Validate deployment settings before starting background services or opening sockets.
pub fn validate_address(url: &str) -> Result<()> {
	verified_address(url).map(|_| ())
}

fn options(url: &str, options: ConnectOptions) -> Result<(String, ConnectOptions, String)> {
	let (address, dir) = verified_address(url)?;
	let chain = std::fs::read(dir.join("tls.crt"))
		.map_err(|_| Error::Conflict("Workload Certificate unavailable".into()))?;
	crate::workload_certificate::require_current(&chain)?;
	let invalid = || Error::Invalid("expected one Workload DNS identity".into());
	let (_, pem) = parse_x509_pem(&chain).map_err(|_| invalid())?;
	let cert = pem.parse_x509().map_err(|_| invalid())?;
	let san = cert
		.subject_alternative_name()
		.map_err(|_| invalid())?
		.ok_or_else(invalid)?;
	let [GeneralName::DNSName(name)] = san.value.general_names.as_slice() else {
		return Err(invalid());
	};
	Ok((
		address.to_string(),
		options
			.require_tls(true)
			.ignore_discovered_servers()
			.custom_inbox_prefix(format!("_INBOX.{name}"))
			.add_root_certificates(dir.join("ca.pem"))
			.add_client_certificate(dir.join("tls.crt"), dir.join("tls.key")),
		name.to_string(),
	))
}

/// Check the broker's authenticated identity before exposing its connection.
pub async fn connect(url: &str) -> Result<Client> {
	connect_with(url, |options| options).await
}

/// Each physical connection must verify the broker's mapped user. Suppress the
/// library's automatic reconnect (max_reconnects(0) means unlimited in 0.46).
pub async fn connect_with(
	url: &str,
	configure: impl FnOnce(ConnectOptions) -> ConnectOptions,
) -> Result<Client> {
	// Other dependencies enable a second rustls provider, so the process default is not
	// chosen automatically. Installing the same one twice is harmless.
	let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
	let used = std::sync::atomic::AtomicBool::new(false);
	let one_connection = ConnectOptions::with_auth_callback(move |_| {
		let first = !used.swap(true, std::sync::atomic::Ordering::AcqRel);
		async move {
			if first {
				Ok(async_nats::Auth::new())
			} else {
				Err(async_nats::AuthError::new(
					"connection requires fresh Workload verification",
				))
			}
		}
	});
	let (address, options, name) = options(url, configure(one_connection).max_reconnects(1))?;
	let denied = || Error::Invalid("NATS did not authenticate the Workload Certificate".into());
	let client = options.connect(address).await.map_err(|e| {
		use async_nats::ConnectErrorKind;
		if matches!(
			e.kind(),
			ConnectErrorKind::Authentication
				| ConnectErrorKind::AuthorizationViolation
				| ConnectErrorKind::ServerParse
				| ConnectErrorKind::Tls
		) {
			return denied();
		}
		Error::upstream(
			aidash_application::upstream::Service::Nats,
			"connect to NATS",
			e.to_string(),
		)
	})?;
	if !client.server_info().tls_required || !client.server_info().auth_required {
		return Err(denied());
	}
	let reply = tokio::time::timeout(
		Duration::from_secs(2),
		client.request("$SYS.REQ.USER.INFO", Default::default()),
	)
	.await
	.map_err(|_| {
		Error::upstream(
			aidash_application::upstream::Service::Nats,
			"verify user",
			"NATS identity check timed out",
		)
	})?
	.map_err(|_| {
		Error::upstream(
			aidash_application::upstream::Service::Nats,
			"verify user",
			"NATS identity check unavailable",
		)
	})?;
	let info: serde_json::Value = serde_json::from_slice(&reply.payload).map_err(|_| denied())?;
	if info.pointer("/data/user").and_then(|v| v.as_str()) != Some(name.as_str()) {
		return Err(denied());
	}
	Ok(client)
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
	pub(super) fn retire(client: Client) -> Self {
		Self(Arc::new(Timer(tokio::spawn(async move {
			tokio::time::sleep(Duration::from_secs(3600)).await;
			let _ = client.drain().await;
		}))))
	}
}

#[cfg(test)]
mod tests;
