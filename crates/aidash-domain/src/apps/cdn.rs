//! CDN allowlist and pinned SRI dependency validation for Tenant Apps (#1658 d4).
use crate::{Error, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

/// Default browser library CDN hosts permitted when a Deployment does not override the list.
pub const DEFAULT_CDN_ALLOWLIST: &[&str] =
	&["cdn.jsdelivr.net", "unpkg.com", "cdnjs.cloudflare.com"];

/// A pinned browser library loaded from an allowlisted CDN with Subresource Integrity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CdnDependency {
	pub name: String,
	pub version: String,
	pub url: String,
	pub integrity: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub crossorigin: Option<String>,
}

/// Normalize a bare CDN hostname (with optional `:port`), returning `None` if it
/// contains a scheme, path, wildcard, whitespace, or any character unsafe in CSP.
pub fn normalize_cdn_host(raw: &str) -> Option<String> {
	let trimmed = raw.trim().to_ascii_lowercase();
	if trimmed.is_empty()
		|| trimmed.contains(['/', '\\', '?', '#', '@', '*', ';', '\'', '"', '[', ']'])
		|| trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
	{
		return None;
	}
	let (host, port) = match trimmed.rsplit_once(':') {
		Some((host, port)) => {
			if host.contains(':') || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
				return None;
			}
			let parsed: u16 = port.parse().ok()?;
			if parsed == 0 {
				return None;
			}
			(host, Some(parsed))
		}
		None => (trimmed.as_str(), None),
	};
	if host.starts_with('.') || host.ends_with('.') {
		return None;
	}
	let labels: Vec<&str> = host.split('.').collect();
	if (labels.len() < 2 && host != "localhost")
		|| labels.iter().any(|label| {
			label.is_empty()
				|| label.len() > 63
				|| label.starts_with('-')
				|| label.ends_with('-')
				|| !label
					.bytes()
					.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
		}) {
		return None;
	}
	Some(match port {
		Some(port) => format!("{host}:{port}"),
		None => host.to_owned(),
	})
}

/// Validate a Deployment-configured CDN allowlist host.
pub fn validate_cdn_host(host: &str) -> Result<String> {
	normalize_cdn_host(host)
		.ok_or_else(|| Error::Invalid(format!("invalid CDN allowlist host '{host}'")))
}

fn validate_sri(integrity: &str) -> Result<()> {
	let trimmed = integrity.trim();
	if trimmed.is_empty()
		|| trimmed != integrity
		|| trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
	{
		return Err(Error::Invalid(
			"CDN integrity must be a single sha256-/sha384-/sha512- SRI hash".into(),
		));
	}
	let (algorithm, digest) = trimmed.split_once('-').ok_or_else(|| {
		Error::Invalid("CDN integrity must use sha256-, sha384-, or sha512- prefix".into())
	})?;
	let expected_len = match algorithm {
		"sha256" => 32,
		"sha384" => 48,
		"sha512" => 64,
		other => {
			return Err(Error::Invalid(format!(
				"unsupported CDN integrity algorithm '{other}'; use sha256, sha384, or sha512"
			)));
		}
	};
	let decoded = STANDARD
		.decode(digest)
		.map_err(|_| Error::Invalid("CDN integrity digest is not valid standard base64".into()))?;
	if decoded.len() != expected_len {
		return Err(Error::Invalid(format!(
			"CDN integrity {algorithm} digest must decode to {expected_len} bytes, got {}",
			decoded.len()
		)));
	}
	Ok(())
}

fn url_host_with_port(url: &Url) -> Option<String> {
	let host = url.host_str()?.to_ascii_lowercase();
	Some(match url.port() {
		Some(port) => format!("{host}:{port}"),
		None => host,
	})
}

fn is_version_boundary_before(ch: Option<char>) -> bool {
	matches!(ch, Some('@' | '/' | '-' | '_'))
}

fn is_version_boundary_after(ch: Option<char>) -> bool {
	match ch {
		None | Some('/' | '@' | '_' | '-') => true,
		Some('.') => true,
		Some(c) => !c.is_ascii_alphanumeric(),
	}
}

fn path_pins_version(path: &str, version: &str) -> bool {
	let lower = path.to_ascii_lowercase();
	if lower.contains('*')
		|| lower.contains('^')
		|| lower.contains('~')
		|| lower.contains("%2a")
		|| lower.contains("%5e")
		|| lower.contains("%7e")
	{
		return false;
	}
	for segment in lower.split('/') {
		if matches!(
			segment,
			"latest" | "next" | "canary" | "main" | "master" | "head"
		) {
			return false;
		}
		if let Some((_, tag)) = segment.rsplit_once('@')
			&& !segment.starts_with('@')
			&& matches!(
				tag,
				"latest" | "next" | "canary" | "main" | "master" | "head" | "x" | ""
			) {
			return false;
		}
	}
	// Reject floating npm tags even in scoped package paths such as `@scope/pkg@latest`.
	for marker in [
		"@latest", "@next", "@canary", "@main", "@master", "@head", "@x",
	] {
		if let Some(pos) = lower.find(marker) {
			let after = lower[pos + marker.len()..].chars().next();
			if matches!(after, None | Some('/' | '-' | '.' | '_')) {
				return false;
			}
		}
	}
	let mut search_start = 0;
	while let Some(offset) = path[search_start..].find(version) {
		let start = search_start + offset;
		let end = start + version.len();
		let before = path[..start].chars().next_back();
		let after = path[end..].chars().next();
		// Reject matching a shorter prefix of a longer version such as `2.0.4` in `2.0.41` or `2.0.4.1`.
		let extended_numeric = if after == Some('.') {
			path[end + 1..]
				.chars()
				.next()
				.is_some_and(|c| c.is_ascii_digit())
		} else {
			false
		};
		if is_version_boundary_before(before)
			&& is_version_boundary_after(after)
			&& !extended_numeric
			&& (before != Some('@') || matches!(after, None | Some('/')))
		{
			return true;
		}
		search_start = start + 1;
	}
	false
}

/// Validate one CDN dependency against the Deployment's allowlist, pinning rules,
/// and Subresource Integrity requirements.
pub fn validate_cdn_dependency(dep: &CdnDependency, cdn_allowlist: &[String]) -> Result<()> {
	if dep.name.trim().is_empty()
		|| dep.name != dep.name.trim()
		|| dep
			.name
			.chars()
			.any(|c| c.is_control() || c.is_whitespace())
	{
		return Err(Error::Invalid(format!(
			"invalid CDN dependency name '{}'",
			dep.name
		)));
	}
	semver::Version::parse(&dep.version).map_err(|_| {
		Error::Invalid(format!(
			"CDN dependency '{}' version '{}' must be an exact semantic version",
			dep.name, dep.version
		))
	})?;
	let parsed = Url::parse(&dep.url).map_err(|_| {
		Error::Invalid(format!(
			"CDN dependency '{}' URL '{}' is not a valid URL",
			dep.name, dep.url
		))
	})?;
	if parsed.scheme() != "https" {
		return Err(Error::Invalid(format!(
			"CDN dependency '{}' URL must use https://",
			dep.name
		)));
	}
	if !parsed.username().is_empty() || parsed.password().is_some() {
		return Err(Error::Invalid(format!(
			"CDN dependency '{}' URL must not include credentials",
			dep.name
		)));
	}
	if parsed.query().is_some() || parsed.fragment().is_some() {
		return Err(Error::Invalid(format!(
			"CDN dependency '{}' URL must not include query parameters or fragments",
			dep.name
		)));
	}
	let host = url_host_with_port(&parsed)
		.ok_or_else(|| Error::Invalid(format!("CDN dependency '{}' URL has no host", dep.name)))?;
	let allowed = cdn_allowlist
		.iter()
		.filter_map(|entry| normalize_cdn_host(entry))
		.any(|entry| entry == host);
	if !allowed {
		return Err(Error::Invalid(format!(
			"CDN dependency '{}' host '{host}' is not in the CDN allowlist",
			dep.name
		)));
	}
	if !path_pins_version(parsed.path(), &dep.version) {
		return Err(Error::Invalid(format!(
			"CDN dependency '{}' URL '{}' must pin exact version '{}'",
			dep.name, dep.url, dep.version
		)));
	}
	validate_sri(&dep.integrity)?;
	if let Some(crossorigin) = &dep.crossorigin
		&& !matches!(crossorigin.as_str(), "anonymous" | "use-credentials")
	{
		return Err(Error::Invalid(format!(
			"CDN dependency '{}' crossorigin '{crossorigin}' must be 'anonymous' or 'use-credentials'",
			dep.name
		)));
	}
	Ok(())
}
