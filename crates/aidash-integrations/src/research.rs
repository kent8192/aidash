//! Aidash's page reader, the one implementation of page reading (#987).
pub mod page;
pub mod pdf;
#[cfg(feature = "test-support")]
pub mod test_support;

use aidash_domain::{capabilities::outbound::public_ip, research::Failure};
use std::net::IpAddr;
use url::{Host, Url};

/// Literal destination checks shared by every page provider: http on port 80
/// or https on port 443, no credentials, and no name or address that is
/// non-public by construction. Resolved addresses are checked again at dispatch.
pub fn admit_public_url(url: &Url) -> Result<(), Failure> {
	admit_public_http_url(url, true)
}

pub(crate) fn admit_public_http_url(url: &Url, standard_ports_only: bool) -> Result<(), Failure> {
	#[cfg(feature = "test-support")]
	if let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default())
		&& url.scheme() == "http"
		&& url.username().is_empty()
		&& url.password().is_none()
		&& test_support::permitted(host, port)
	{
		return Ok(());
	}
	if !matches!(url.scheme(), "http" | "https")
		|| (standard_ports_only
			&& !matches!(
				(url.scheme(), url.port_or_known_default()),
				("http", Some(80)) | ("https", Some(443))
			)) || !url.username().is_empty()
		|| url.password().is_some()
	{
		return Err(Failure::NonPublicDestination);
	}
	match url.host() {
		Some(Host::Ipv4(ip)) if public_ip(IpAddr::V4(ip)) => Ok(()),
		Some(Host::Ipv6(ip)) if public_ip(IpAddr::V6(ip)) => Ok(()),
		Some(Host::Domain(name)) => {
			let name = name.trim_end_matches('.').to_ascii_lowercase();
			let local = ["localhost", "local", "internal", "localdomain", "home.arpa"]
				.iter()
				.any(|suffix| name == *suffix || name.ends_with(&format!(".{suffix}")));
			if local || !name.contains('.') {
				Err(Failure::NonPublicDestination)
			} else {
				Ok(())
			}
		}
		_ => Err(Failure::NonPublicDestination),
	}
}

#[cfg(test)]
mod tests;
