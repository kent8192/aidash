//! Workspace Secrets (ADR 0051, ADR 0282): named, write-only values the Owner
//! stores so that the Workspace's tools can send them, and only to the hosts
//! recorded with each. The value lives in the Secret Store and is never
//! returned. Deleting the Workspace purges it.
use crate::ids::WorkspaceId;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// What a tool call fails with when the Workspace Secret it names is missing,
/// deleted or no longer permitted to reach the tool's host.
pub const UNAVAILABLE: &str = "secret_unavailable";
/// What a call fails with when the server refused the pasted secret it carried: a `401`, or a
/// `403` with `insufficient_scope`. The operation did not execute, and no connection a person
/// could make would change the answer, so nothing waits for one.
pub const REJECTED: &str = "secret_rejected";
/// The most hosts one Workspace Secret may record.
pub const MAX_HOSTS: usize = 16;
/// Shown beside every Workspace Secret a definition would send (#296): the
/// call goes outside Aidash's own providers.
pub const WARNING: &str = "Aidash's guarantees, such as zero data retention and Usage Records, do not apply to calls that carry a Workspace Secret.";

/// A Workspace Secret's name: what definitions write in `secret`.
pub fn validate_name(name: &str) -> Result<()> {
	let mut chars = name.chars();
	let first = chars.next();
	if name.len() > 64
		|| !first.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
		|| !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
	{
		return Err(Error::Invalid(
			"a Workspace Secret name has 1 to 64 lowercase letters, digits, '-' or '_' and starts with a letter or digit".into(),
		));
	}
	Ok(())
}

/// Whether `name` may carry a Workspace Secret: a header the Credential Broker
/// attaches (`aidash_capability::workspace_secret::Attach`). It mirrors the
/// broker's rule exactly, because the domain cannot depend on the capability
/// crate; a test in `aidash-application` pins the two together.
pub fn header_valid(name: &str) -> bool {
	let name = name.to_ascii_lowercase();
	!name.is_empty()
		&& name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
		&& !matches!(
			name.as_str(),
			"host"
				| "connection"
				| "transfer-encoding"
				| "content-length"
				| "cookie" | "proxy-authorization"
				| "upgrade" | "te"
				| "trailer" | "expect"
		) && !name.starts_with("sec-")
		&& !name.starts_with("x-forwarded-")
		&& !name.starts_with("x-aidash-")
}

/// A recorded host: a lowercase DNS name or IP literal, without scheme, port,
/// path or credentials. Any port of a recorded host is permitted.
pub fn normalize_host(host: &str) -> Result<String> {
	let invalid = || Error::Invalid("a Workspace Secret host is a bare host name".into());
	let host = host.trim().to_ascii_lowercase();
	if host.is_empty() || host.len() > 253 || host.contains(['/', '@', ':', '?', '#', ' ', '*']) {
		return Err(invalid());
	}
	// Reuse the URL host grammar so that recorded and requested hosts agree.
	let parsed = url::Url::parse(&format!("https://{host}/")).map_err(|_| invalid())?;
	if parsed.host_str() != Some(host.as_str()) {
		return Err(invalid());
	}
	Ok(host)
}

/// Normalizes and de-duplicates a Workspace Secret's hosts.
pub fn normalize_hosts(hosts: &[String]) -> Result<Vec<String>> {
	if hosts.is_empty() || hosts.len() > MAX_HOSTS {
		return Err(Error::Invalid(format!(
			"a Workspace Secret records 1 to {MAX_HOSTS} hosts"
		)));
	}
	let mut normalized = Vec::with_capacity(hosts.len());
	for host in hosts {
		let host = normalize_host(host)?;
		if !normalized.contains(&host) {
			normalized.push(host);
		}
	}
	normalized.sort();
	Ok(normalized)
}

/// The host a tool or test endpoint would send a Workspace Secret to. A Workspace
/// Secret never travels in plaintext: the endpoint is HTTPS, or HTTP to a
/// literal loopback address.
pub fn endpoint_host(endpoint: &str) -> Result<String> {
	crate::configuration::validate_endpoint(endpoint)?;
	let url =
		url::Url::parse(endpoint).map_err(|_| Error::Invalid("invalid endpoint URL".into()))?;
	if url.scheme() != "https"
		&& !matches!(url.host(), Some(url::Host::Ipv4(address)) if address.is_loopback())
		&& !matches!(url.host(), Some(url::Host::Ipv6(address)) if address.is_loopback())
	{
		return Err(Error::Invalid(
			"a Workspace Secret endpoint requires HTTPS or a literal loopback HTTP address".into(),
		));
	}
	url.host_str()
		.map(str::to_ascii_lowercase)
		.ok_or_else(|| Error::Invalid("invalid endpoint URL".into()))
}

/// Whether a Workspace Secret with these recorded hosts may go to `endpoint`.
pub fn permits(hosts: &[String], endpoint: &str) -> Result<bool> {
	let host = endpoint_host(endpoint)?;
	Ok(hosts.contains(&host))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum State {
	/// The metadata exists before its value does, and expires if the write never finishes.
	Pending,
	Active,
	/// Deleted: the value is gone or being removed, and the name is free again.
	Deleted,
}

/// A Workspace Secret's metadata. The value is only ever in the Secret Store.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceSecret {
	pub id: Uuid,
	pub workspace_id: WorkspaceId,
	pub name: String,
	/// The hosts this Workspace Secret may be sent to, sorted.
	pub hosts: Vec<String>,
	/// Adapter metadata, never part of an API projection.
	pub secret_resource: String,
	pub pinned_version: Option<String>,
	pub fingerprint: String,
	pub last4: String,
	pub state: State,
	pub created_at: DateTime<Utc>,
	/// When the value or the hosts last changed.
	pub updated_at: DateTime<Utc>,
	pub revision: i64,
}
impl WorkspaceSecret {
	pub fn check_revision(&self, expected: i64) -> Result<()> {
		if self.revision != expected {
			return Err(Error::Conflict("stale Workspace Secret revision".into()));
		}
		Ok(())
	}
	pub fn require_active(&self) -> Result<&str> {
		match (self.state, self.pinned_version.as_deref()) {
			(State::Active, Some(version)) => Ok(version),
			_ => Err(Error::Conflict("Workspace Secret is not active".into())),
		}
	}
}

/// What a definition would send: one Workspace Secret to one host. A person sees
/// these before saving the definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(rename = "WorkspaceSecretDisclosure")]
pub struct Disclosure {
	pub secret: String,
	pub host: String,
}

/// The Workspace Secrets an Agent definition's Agent Plugin servers use, each with the server URL
/// it goes to.
pub fn plugin_targets(entry: &crate::registry::Entry) -> Vec<(String, String)> {
	if entry.kind != "agent" {
		return Vec::new();
	}
	let Ok(agent) = crate::registry::bindings::AgentBindings::from_stored(entry.config.clone())
	else {
		return Vec::new();
	};
	crate::agent_plugin::server_secrets(&agent.agent_plugins, &agent.agent_plugin_settings)
		.into_iter()
		.map(|(secret, server)| (secret.name.clone(), server.url.as_str().to_owned()))
		.collect()
}

pub fn definition_secret_names(entry: &crate::registry::Entry) -> Vec<String> {
	let mut names: Vec<String> = Vec::new();
	let targets = plugin_targets(entry);
	for (name, _) in targets {
		if !names.contains(&name) {
			names.push(name);
		}
	}
	names
}

#[cfg(test)]
mod tests;
