// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! `[dashboard.gcip]` and the managed source that Cloud Environments write.
use aidash_server::{Error, Result};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::fmt;

/// NIST SP 800-63B-4 AAL1 caps the overall session at 30 days; it is also the bound.
const SESSION_ABSOLUTE_SECONDS: i64 = 2_592_000;
const SESSION_IDLE_SECONDS: i64 = 604_800;

fn absolute_seconds() -> i64 {
	SESSION_ABSOLUTE_SECONDS
}

fn idle_seconds() -> i64 {
	SESSION_IDLE_SECONDS
}

/// Origin that serves the Firebase sign-in helper (`/__/auth/*`) to the browser.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthHelper {
	/// Google's `<project>.firebaseapp.com`; needs no proxy but is cross-origin.
	#[default]
	Firebase,
	/// The public origin, which must transparently proxy `/__/auth/*` to Firebase.
	PublicOrigin,
}

/// `[dashboard.gcip]`, which only the Enterprise build reads.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcipConfig {
	pub project_id: String,
	pub web_api_key: String,
	pub public_origin: String,
	/// Default pool for addresses without a dedicated sign-in domain.
	#[serde(default)]
	pub shared_pool: Option<String>,
	#[serde(default)]
	pub providers: std::collections::BTreeMap<String, Vec<String>>,
	#[serde(default)]
	pub password_sign_up: std::collections::BTreeSet<String>,
	/// Pools whose MFA Requirement is `mandatory`. Only a sign-in page hint that
	/// leads a user with no second factor through enrollment; GCIP enforces the
	/// Requirement and second-factor claims are never authority.
	#[serde(default)]
	pub mfa_mandatory: std::collections::BTreeSet<String>,
	/// Sign-in Domain → GCIP pool ID. Routing only; never authority.
	#[serde(default)]
	pub sign_in_domains: std::collections::BTreeMap<String, String>,
	#[serde(default)]
	pub auth_helper: AuthHelper,
	#[serde(default = "absolute_seconds")]
	pub session_absolute_seconds: i64,
	#[serde(default = "idle_seconds")]
	pub session_idle_seconds: i64,
}
impl fmt::Debug for GcipConfig {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("GcipConfig")
			.field("project_id", &self.project_id)
			.field("public_origin", &self.public_origin)
			.field("shared_pool", &self.shared_pool)
			.field("auth_helper", &self.auth_helper)
			.finish_non_exhaustive()
	}
}
impl GcipConfig {
	pub(super) fn admits(&self, pool: &str) -> bool {
		self.shared_pool.as_deref() == Some(pool)
			|| self.sign_in_domains.values().any(|routed| routed == pool)
	}

	/// Firebase `authDomain`: a host with an optional port, never a URL.
	pub fn auth_domain(&self) -> String {
		match self.auth_helper {
			AuthHelper::Firebase => format!("{}.firebaseapp.com", self.project_id),
			AuthHelper::PublicOrigin => {
				let origin = self.public_origin.trim_end_matches('/');
				origin
					.split_once("://")
					.map_or(origin, |(_, authority)| authority)
					.to_owned()
			}
		}
	}
	pub fn normalized(&self) -> Result<Self> {
		if self.project_id.is_empty()
			|| self.project_id.len() > 63
			|| !self
				.project_id
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b == b'-')
			|| self.web_api_key.trim().is_empty()
		{
			return Err(Error::Invalid(
				"dashboard.gcip requires a project ID and web API key".into(),
			));
		}
		let origin = Url::parse(&self.public_origin)
			.map_err(|_| Error::Invalid("invalid dashboard.gcip.public_origin".into()))?;
		if origin.scheme() != "https"
			|| origin.host_str().is_none()
			|| !origin.username().is_empty()
			|| origin.password().is_some()
			|| origin.query().is_some()
			|| origin.fragment().is_some()
			|| origin.path() != "/"
		{
			return Err(Error::Invalid(
				"invalid dashboard.gcip.public_origin".into(),
			));
		}
		for pool in self.shared_pool.iter().chain(self.sign_in_domains.values()) {
			if pool.is_empty()
				|| pool.len() > 128
				|| !pool.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
			{
				return Err(Error::Invalid("invalid GCIP pool ID".into()));
			}
		}
		if self
			.providers
			.keys()
			.chain(self.password_sign_up.iter())
			.chain(self.mfa_mandatory.iter())
			.any(|pool| !self.admits(pool))
		{
			return Err(Error::Invalid(
				"GCIP provider configuration names an unknown pool".into(),
			));
		}
		if self.providers.values().flatten().any(|id| {
			id != "password"
				&& id != "google.com"
				&& !id.starts_with("saml.")
				&& !id.starts_with("oidc.")
		}) {
			return Err(Error::Invalid("unsupported GCIP sign-in provider".into()));
		}
		// Runtime lookups use the configured keys, so they must already be in the
		// canonical form that addresses are normalized to (lowercase IDNA ASCII).
		for domain in self.sign_in_domains.keys() {
			if sign_in_domain(domain).as_ref() != Some(domain) {
				return Err(Error::Invalid(
					"GCIP Sign-in Domains must be lowercase ASCII DNS names".into(),
				));
			}
		}
		if !(60..=SESSION_ABSOLUTE_SECONDS).contains(&self.session_idle_seconds)
			|| !(60..=SESSION_ABSOLUTE_SECONDS).contains(&self.session_absolute_seconds)
			|| self.session_idle_seconds > self.session_absolute_seconds
		{
			return Err(Error::Invalid("invalid GCIP session lifetime".into()));
		}
		Ok(Self {
			public_origin: origin.origin().ascii_serialization(),
			..self.clone()
		})
	}
}

/// Canonical form of a Sign-in Domain: IDNA ASCII, lowercase, at least two DNS
/// labels and no trailing dot. Returns `None` for anything else.
pub fn sign_in_domain(raw: &str) -> Option<String> {
	// The URL host parser percent-decodes its input, so only DNS characters
	// (and non-ASCII for IDN) may reach it; `%61cme.com` must not become `acme.com`.
	if raw.is_empty()
		|| raw.len() > 253
		|| raw.ends_with('.')
		|| raw
			.bytes()
			.any(|b| b.is_ascii() && !(b.is_ascii_alphanumeric() || b == b'-' || b == b'.'))
	{
		return None;
	}
	let url::Host::Domain(domain) = url::Host::parse(raw).ok()? else {
		return None;
	};
	let labels = domain.split('.').collect::<Vec<_>>();
	(domain.len() <= 253
		&& labels.len() >= 2
		&& labels.iter().all(|label| {
			(1..=63).contains(&label.len())
				&& !label.starts_with('-')
				&& !label.ends_with('-')
				&& label
					.bytes()
					.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
		}))
	.then_some(domain)
}

/// A Sign-in Domain only routes sign-in to a GCIP pool; it grants no authority.
/// Malformed addresses and unmapped domains are indistinguishable (`None`).
/// The local part must be an RFC 5322 dot-atom of ASCII `atext`; quoted and
/// internationalized local parts are not supported.
pub fn routed_pool<'a>(
	sign_in_domains: &'a std::collections::BTreeMap<String, String>,
	email: &str,
) -> Option<&'a str> {
	let email = email.trim();
	if email.len() > 320 {
		return None;
	}
	let (local, domain) = email.split_once('@')?;
	let atext = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~-".contains(&b);
	if local.len() > 64
		|| domain.contains('@')
		|| !local
			.split('.')
			.all(|atom| !atom.is_empty() && atom.bytes().all(atext))
	{
		return None;
	}
	sign_in_domains
		.get(&sign_in_domain(domain)?)
		.map(String::as_str)
}

/// `AIDASH_GCIP_SETTINGS`: a JSON file holding only `{"dashboard":{"gcip":...}}`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
	dashboard: Dashboard,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dashboard {
	gcip: GcipConfig,
}

pub(super) fn load(path: &std::path::Path) -> Result<GcipConfig> {
	let envelope: Envelope = serde_json::from_slice(&std::fs::read(path)?)
		.map_err(|_| Error::Invalid("invalid managed GCIP settings".into()))?;
	Ok(envelope.dashboard.gcip)
}

#[cfg(test)]
mod tests;
