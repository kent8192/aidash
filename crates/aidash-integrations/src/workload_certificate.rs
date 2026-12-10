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
