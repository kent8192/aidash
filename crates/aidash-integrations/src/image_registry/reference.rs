//! OCI image reference parsing and normalization (ADR 0295).

use crate::{Error, Result};
use aidash_domain::run_environment::strip_reference_credentials;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReferenceTarget {
	Tag(String),
	Digest(String),
}

impl ReferenceTarget {
	pub fn as_str(&self) -> &str {
		match self {
			Self::Tag(t) | Self::Digest(t) => t,
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OciReference {
	pub host: String,
	pub port: Option<u16>,
	pub repository: String,
	pub target: ReferenceTarget,
}

impl OciReference {
	/// Parse an external OCI image reference, stripping any credentials, query, or fragment.
	pub fn parse(raw: &str) -> Result<Self> {
		let cleaned = strip_reference_credentials(raw);
		let cleaned = cleaned.trim();
		let cleaned = cleaned
			.strip_prefix("https://")
			.or_else(|| cleaned.strip_prefix("http://"))
			.unwrap_or(cleaned);
		if cleaned.is_empty()
			|| cleaned.chars().any(char::is_whitespace)
			|| cleaned.chars().any(char::is_control)
		{
			return Err(Error::Invalid("Invalid OCI image reference".into()));
		}

		let (name_part, target) = if let Some((left, digest)) = cleaned.split_once('@') {
			let hex = digest
				.strip_prefix("sha256:")
				.filter(|h| {
					h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
				})
				.ok_or_else(|| {
					Error::Invalid(format!("Invalid OCI digest in reference: {digest}"))
				})?;
			// If a tag also preceded `@sha256:...`, drop the tag and keep the immutable digest.
			let name_without_tag = strip_tag(left);
			(
				name_without_tag,
				ReferenceTarget::Digest(format!("sha256:{hex}")),
			)
		} else {
			let last_slash = cleaned.rfind('/');
			let last_colon = cleaned.rfind(':');
			match (last_slash, last_colon) {
				(Some(s), Some(c)) if c > s => {
					let tag = &cleaned[c + 1..];
					validate_tag(tag)?;
					(&cleaned[..c], ReferenceTarget::Tag(tag.to_owned()))
				}
				(None, Some(c)) => {
					let tag = &cleaned[c + 1..];
					validate_tag(tag)?;
					(&cleaned[..c], ReferenceTarget::Tag(tag.to_owned()))
				}
				_ => (cleaned, ReferenceTarget::Tag("latest".to_owned())),
			}
		};

		let (host, port, repository) = match name_part.split_once('/') {
			Some((first, rest))
				if first.contains('.') || first.contains(':') || first == "localhost" =>
			{
				let (h, p) = split_host_port(first)?;
				let normalized_host = normalize_host(h);
				let repo = if normalized_host == "registry-1.docker.io" && !rest.contains('/') {
					format!("library/{rest}")
				} else {
					rest.to_owned()
				};
				(normalized_host, p, repo)
			}
			Some((first, rest)) => (
				"registry-1.docker.io".to_owned(),
				None,
				format!("{first}/{rest}"),
			),
			None => (
				"registry-1.docker.io".to_owned(),
				None,
				format!("library/{name_part}"),
			),
		};

		validate_repository(&repository)?;
		Ok(Self {
			host,
			port,
			repository,
			target,
		})
	}

	pub fn authority(&self) -> String {
		match self.port {
			Some(p) => format!("{}:{p}", self.host),
			None => self.host.clone(),
		}
	}

	pub fn base_url(&self, scheme: &str) -> String {
		format!("{scheme}://{}", self.authority())
	}
}

fn strip_tag(input: &str) -> &str {
	let last_slash = input.rfind('/');
	let last_colon = input.rfind(':');
	match (last_slash, last_colon) {
		(Some(s), Some(c)) if c > s => &input[..c],
		(None, Some(c)) => &input[..c],
		_ => input,
	}
}

fn split_host_port(raw: &str) -> Result<(&str, Option<u16>)> {
	if let Some((host, port_str)) = raw.rsplit_once(':') {
		if host.is_empty() {
			return Err(Error::Invalid("Empty registry host".into()));
		}
		let port = port_str
			.parse::<u16>()
			.map_err(|_| Error::Invalid(format!("Invalid registry port: {port_str}")))?;
		Ok((host, Some(port)))
	} else {
		if raw.is_empty() {
			return Err(Error::Invalid("Empty registry host".into()));
		}
		Ok((raw, None))
	}
}

fn normalize_host(host: &str) -> String {
	let lower = host.to_ascii_lowercase();
	if lower == "docker.io" || lower == "index.docker.io" {
		"registry-1.docker.io".to_owned()
	} else {
		lower
	}
}

fn validate_tag(tag: &str) -> Result<()> {
	if tag.is_empty()
		|| tag.len() > 128
		|| !tag
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
	{
		return Err(Error::Invalid(format!("Invalid OCI tag: {tag}")));
	}
	Ok(())
}

fn validate_repository(repo: &str) -> Result<()> {
	if repo.is_empty() || repo.len() > 255 {
		return Err(Error::Invalid("Invalid OCI repository name".into()));
	}
	for seg in repo.split('/') {
		if seg.is_empty()
			|| seg == "."
			|| seg == ".."
			|| !seg.bytes().all(|b| {
				b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
			}) {
			return Err(Error::Invalid(format!(
				"Invalid OCI repository segment: {seg}"
			)));
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_and_normalizes_oci_references() {
		let r = OciReference::parse("alpine:3.20").unwrap();
		assert_eq!(r.host, "registry-1.docker.io");
		assert_eq!(r.repository, "library/alpine");
		assert_eq!(r.target, ReferenceTarget::Tag("3.20".into()));

		let r2 =
			OciReference::parse("https://user:secret@ghcr.io/org/app:v1?token=abc#frag").unwrap();
		assert_eq!(r2.host, "ghcr.io");
		assert_eq!(r2.repository, "org/app");
		assert_eq!(r2.target, ReferenceTarget::Tag("v1".into()));

		let digest = format!("sha256:{}", "a".repeat(64));
		let r3 = OciReference::parse(&format!("ghcr.io/org/app:v1@{digest}")).unwrap();
		assert_eq!(r3.target, ReferenceTarget::Digest(digest));
	}
}
