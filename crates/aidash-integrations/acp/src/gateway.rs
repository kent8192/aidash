//! Model access through Aidash's Egress Gateway (ADR 0288).

use std::{collections::BTreeMap, fmt, net::Ipv6Addr};

use serde_json::json;

/// Names the job at the Egress Gateway. The server's `aidash-domain` has the
/// same name, but this crate stays outside its dependency graph.
pub const TOKEN_HEADER: &str = "x-aidash-external-agent-gateway";

/// The Egress Gateway a harness sends its model requests to. The gateway holds
/// the API key; `headers` carry only this job's own token.
#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
	pub base_url: String,
	pub headers: BTreeMap<String, String>,
}

impl fmt::Debug for GatewayConfig {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		let redacted: BTreeMap<&str, &str> = self
			.headers
			.keys()
			.map(|key| (key.as_str(), "<redacted>"))
			.collect();
		formatter
			.debug_struct("GatewayConfig")
			.field("base_url", &self.base_url)
			.field("headers", &redacted)
			.finish()
	}
}

impl GatewayConfig {
	/// Validate URL and header constraints and return the host for `NO_PROXY`.
	pub fn validate(&self) -> Result<String, &'static str> {
		if self.base_url.is_empty()
			|| self.base_url.len() > 2048
			|| self
				.base_url
				.chars()
				.any(|ch| ch.is_control() || ch.is_whitespace())
		{
			return Err("invalid gateway base_url");
		}
		let rest = self
			.base_url
			.strip_prefix("http://")
			.or_else(|| self.base_url.strip_prefix("https://"))
			.ok_or("gateway base_url must use http:// or https://")?;
		let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
		let authority = &rest[..authority_end];
		let suffix = &rest[authority_end..];
		if authority.is_empty() || authority.contains('@') || suffix.starts_with(['?', '#']) {
			return Err("invalid gateway base_url authority");
		}
		let host = if let Some(after_open) = authority.strip_prefix('[') {
			let close = after_open
				.find(']')
				.ok_or("invalid IPv6 host in gateway base_url")?;
			let ipv6 = &after_open[..close];
			ipv6.parse::<Ipv6Addr>()
				.map_err(|_| "invalid IPv6 host in gateway base_url")?;
			let tail = &after_open[close + 1..];
			if !tail.is_empty() {
				let port_str = tail
					.strip_prefix(':')
					.ok_or("invalid port in gateway base_url")?;
				let port: u16 = port_str
					.parse()
					.map_err(|_| "invalid port in gateway base_url")?;
				if port == 0 {
					return Err("invalid port in gateway base_url");
				}
			}
			ipv6.to_owned()
		} else {
			let (host_part, port_part) = match authority.rsplit_once(':') {
				Some((h, p)) => (h, Some(p)),
				None => (authority, None),
			};
			if host_part.is_empty()
				|| host_part.contains(':')
				|| !host_part
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
			{
				return Err("invalid host in gateway base_url");
			}
			if let Some(port_str) = port_part {
				let port: u16 = port_str
					.parse()
					.map_err(|_| "invalid port in gateway base_url")?;
				if port == 0 {
					return Err("invalid port in gateway base_url");
				}
			}
			host_part.to_owned()
		};
		if self.headers.is_empty() || self.headers.len() > 8 {
			return Err("gateway headers must contain 1..=8 entries");
		}
		for (name, value) in &self.headers {
			if name.is_empty() || name.len() > 128 || !is_valid_header_name(name) {
				return Err("invalid gateway header name");
			}
			if value.len() > 4096 || value.chars().any(char::is_control) {
				return Err("invalid gateway header value");
			}
		}
		Ok(host)
	}

	/// The `_meta` with which an adapter takes the gateway in `authenticate`.
	pub(crate) fn into_meta(self) -> serde_json::Map<String, serde_json::Value> {
		let gateway = json!({"baseUrl": self.base_url, "headers": self.headers});
		serde_json::Map::from_iter([("gateway".to_owned(), gateway)])
	}
}

fn is_valid_header_name(name: &str) -> bool {
	name.bytes().all(|b| {
		b.is_ascii_alphanumeric()
			|| matches!(
				b,
				b'!' | b'#'
					| b'$' | b'%' | b'&'
					| b'\'' | b'*' | b'+'
					| b'-' | b'.' | b'^'
					| b'_' | b'`' | b'|'
					| b'~'
			)
	})
}
