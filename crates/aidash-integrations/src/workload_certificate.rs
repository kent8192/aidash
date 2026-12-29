//! Local certificate material shared by the PostgreSQL, NATS and HTTP clients.
use crate::{Error, Result};
use std::path::PathBuf;
use x509_parser::pem::Pem;

pub fn directory() -> PathBuf {
	std::env::var_os("AIDASH_WORKLOAD_DIR")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from("/run/aidash/workload"))
}

/// Issuance caps each certificate at its parent's expiry. Check every presented
/// certificate so an intermediate nearing expiry also makes the process unready.
pub fn seconds_left(chain: &[u8]) -> Result<i64> {
	let invalid = || Error::Invalid("invalid Workload Certificate chain".into());
	let now = chrono::Utc::now().timestamp();
	let mut remaining = None::<i64>;
	for pem in Pem::iter_from_buffer(chain) {
		let pem = pem.map_err(|_| invalid())?;
		let cert = pem.parse_x509().map_err(|_| invalid())?;
		let validity = cert.validity();
		if now < validity.not_before.timestamp() {
			return Err(invalid());
		}
		let seconds = validity.not_after.timestamp() - now;
		remaining = Some(remaining.map_or(seconds, |other| other.min(seconds)));
	}
	remaining.ok_or_else(invalid)
}

pub fn require_current(chain: &[u8]) -> Result<()> {
	if seconds_left(chain)? <= 0 {
		return Err(Error::Conflict("Workload Certificate expired".into()));
	}
	Ok(())
}

pub fn current() -> Result<()> {
	let chain = std::fs::read(directory().join("tls.crt"))
		.map_err(|_| Error::Conflict("Workload Certificate unavailable".into()))?;
	require_current(&chain)
}

pub(crate) async fn http_client(
	directory: &std::path::Path,
	host: &str,
	port: u16,
	connect_host: Option<&str>,
) -> Result<reqwest::Client> {
	let unavailable =
		|_| Error::Conflict("RUNTIME_UNAVAILABLE: Workload certificate unavailable".into());
	let trust = tokio::fs::read(directory.join("ca.pem"))
		.await
		.map_err(unavailable)?;
	let mut pem = tokio::fs::read(directory.join("tls.crt"))
		.await
		.map_err(unavailable)?;
	crate::workload_certificate::require_current(&pem)?;
	pem.extend(
		tokio::fs::read(directory.join("tls.key"))
			.await
			.map_err(unavailable)?,
	);
	let mut builder = reqwest::Client::builder()
		.no_proxy()
		.https_only(true)
		.retry(reqwest::retry::never())
		.redirect(reqwest::redirect::Policy::none())
		.tls_certs_only(reqwest::Certificate::from_pem_bundle(&trust).map_err(crate::http_error)?)
		.identity(reqwest::Identity::from_pem(&pem).map_err(crate::http_error)?);
	if let Some(route) = connect_host {
		let addresses = tokio::net::lookup_host((route, port))
			.await
			.map_err(unavailable)?
			.collect::<Vec<_>>();
		if addresses.is_empty() {
			return Err(Error::Invalid(
				"Workload service address is unavailable".into(),
			));
		}
		builder = builder.resolve_to_addrs(host, &addresses);
	}
	builder.build().map_err(crate::http_error)
}
