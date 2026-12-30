//! Pure OAuth 2.0 loopback-relay validation rules for External Agent sign-in (ADR 0187).

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

use super::Harness;
use crate::{Error, Result};

const MAX_URL_BYTES: usize = 8192;
const MAX_STATE_BYTES: usize = 512;
const MAX_CODE_BYTES: usize = 4096;
const MAX_ERROR_BYTES: usize = 256;
const FORBIDDEN_CALLBACK_KEYS: [&str; 4] = ["access_token", "refresh_token", "id_token", "token"];

/// The sign-in challenge flow supported for an External Agent account.
/// Explicit flow tagging lets future RFC 8628 Device Code or ACP Remote OAuth
/// flows coexist without changing the boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SignInFlow {
	LoopbackRedirect,
}

/// The live vendor OAuth challenge captured inside the isolated sign-in Pod
/// and returned exclusively to the person whose Personal Tenant it is for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Challenge {
	pub flow: SignInFlow,
	pub harness: Harness,
	pub authorization_url: String,
	pub callback_host: String,
	pub callback_port: u16,
	pub callback_path: String,
}

struct VendorRule {
	origin: &'static str,
	paths: &'static [&'static str],
	callback_paths: &'static [&'static str],
}

fn vendor_rules(harness: Harness) -> &'static [VendorRule] {
	match harness {
		Harness::Codex => &[VendorRule {
			origin: "https://auth.openai.com",
			paths: &["/oauth/authorize"],
			callback_paths: &["/auth/callback"],
		}],
		Harness::Antigravity => &[VendorRule {
			origin: "https://accounts.google.com",
			paths: &["/o/oauth2/auth", "/o/oauth2/v2/auth"],
			callback_paths: &["/auth/callback", "/oauth2callback"],
		}],
		Harness::ClaudeCode => &[
			VendorRule {
				origin: "https://claude.com",
				paths: &["/cai/oauth/authorize"],
				callback_paths: &["/callback"],
			},
			VendorRule {
				origin: "https://claude.ai",
				paths: &["/oauth/authorize"],
				callback_paths: &["/callback"],
			},
		],
	}
}

fn bounded(value: &str, max: usize) -> bool {
	!value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn unique_query(url: &Url) -> Option<HashMap<String, String>> {
	let mut params = HashMap::new();
	for (key, value) in url.query_pairs() {
		if key.chars().any(char::is_control) || value.chars().any(char::is_control) {
			return None;
		}
		if params
			.insert(key.into_owned(), value.into_owned())
			.is_some()
		{
			return None;
		}
	}
	Some(params)
}

/// Validate a Pod-captured OAuth challenge against the harness's vendor allowlist
/// and return its single-use `state` parameter.
pub fn validate_challenge(expected: Harness, challenge: &Challenge) -> Result<String> {
	let invalid = || Error::Invalid("invalid External Agent sign-in challenge".into());
	if challenge.flow != SignInFlow::LoopbackRedirect
		|| challenge.harness != expected
		|| !bounded(&challenge.authorization_url, MAX_URL_BYTES)
		|| !matches!(challenge.callback_host.as_str(), "localhost" | "127.0.0.1")
		|| challenge.callback_port < 1024
		|| !bounded(&challenge.callback_path, 256)
		|| !challenge.callback_path.starts_with('/')
	{
		return Err(invalid());
	}
	let url = Url::parse(&challenge.authorization_url).map_err(|_| invalid())?;
	if url.scheme() != "https"
		|| !url.username().is_empty()
		|| url.password().is_some()
		|| url.fragment().is_some()
	{
		return Err(invalid());
	}
	let origin = url.origin().ascii_serialization();
	let rule = vendor_rules(expected)
		.iter()
		.find(|rule| rule.origin == origin && rule.paths.contains(&url.path()))
		.ok_or_else(invalid)?;
	if !rule
		.callback_paths
		.contains(&challenge.callback_path.as_str())
	{
		return Err(invalid());
	}
	let params = unique_query(&url).ok_or_else(invalid)?;
	if params.get("response_type").map(String::as_str) != Some("code") {
		return Err(invalid());
	}
	let state = params
		.get("state")
		.filter(|value| bounded(value, MAX_STATE_BYTES))
		.ok_or_else(invalid)?
		.clone();
	let expected_redirect = format!(
		"http://{}:{}{}",
		challenge.callback_host, challenge.callback_port, challenge.callback_path
	);
	if params.get("redirect_uri").map(String::as_str) != Some(expected_redirect.as_str()) {
		return Err(invalid());
	}
	Ok(state)
}

/// Validate a single-use loopback callback URL submitted by that person
/// against the live sign-in challenge before relaying it to the sign-in Pod.
pub fn validate_callback_url(challenge: &Challenge, callback_url: &str) -> Result<()> {
	let invalid = || Error::Invalid("invalid External Agent sign-in callback URL".into());
	let expected_state = validate_challenge(challenge.harness, challenge)?;
	if !bounded(callback_url, MAX_URL_BYTES) {
		return Err(invalid());
	}
	let url = Url::parse(callback_url).map_err(|_| invalid())?;
	if url.scheme() != "http"
		|| !url.username().is_empty()
		|| url.password().is_some()
		|| url.fragment().is_some()
		|| url.host_str() != Some(challenge.callback_host.as_str())
		|| url.port() != Some(challenge.callback_port)
		|| url.path() != challenge.callback_path
	{
		return Err(invalid());
	}
	let params = unique_query(&url).ok_or_else(invalid)?;
	if params
		.keys()
		.any(|key| FORBIDDEN_CALLBACK_KEYS.contains(&key.to_ascii_lowercase().as_str()))
	{
		return Err(invalid());
	}
	if params.get("state").map(String::as_str) != Some(expected_state.as_str()) {
		return Err(invalid());
	}
	match (params.get("code"), params.get("error")) {
		(Some(code), None) if bounded(code, MAX_CODE_BYTES) => Ok(()),
		(None, Some(error)) if bounded(error, MAX_ERROR_BYTES) => Ok(()),
		_ => Err(invalid()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn challenge(harness: Harness) -> Challenge {
		match harness {
			Harness::Codex => Challenge {
				flow: SignInFlow::LoopbackRedirect,
				harness,
				authorization_url: "https://auth.openai.com/oauth/authorize?response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&state=codex-state".into(),
				callback_host: "127.0.0.1".into(),
				callback_port: 1455,
				callback_path: "/auth/callback".into(),
			},
			Harness::Antigravity => Challenge {
				flow: SignInFlow::LoopbackRedirect,
				harness,
				authorization_url: "https://accounts.google.com/o/oauth2/auth?response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A38331%2Fauth%2Fcallback&state=google-state".into(),
				callback_host: "localhost".into(),
				callback_port: 38331,
				callback_path: "/auth/callback".into(),
			},
			Harness::ClaudeCode => Challenge {
				flow: SignInFlow::LoopbackRedirect,
				harness,
				authorization_url: "https://claude.com/cai/oauth/authorize?response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A35475%2Fcallback&state=claude-state".into(),
				callback_host: "localhost".into(),
				callback_port: 35475,
				callback_path: "/callback".into(),
			},
		}
	}

	#[test]
	fn accepts_all_three_vendor_challenges_and_matching_callbacks() {
		for (harness, expected_state, callback) in [
			(
				Harness::Codex,
				"codex-state",
				"http://127.0.0.1:1455/auth/callback?code=one-use&state=codex-state",
			),
			(
				Harness::Antigravity,
				"google-state",
				"http://localhost:38331/auth/callback?code=one-use&state=google-state&scope=openid",
			),
			(
				Harness::ClaudeCode,
				"claude-state",
				"http://localhost:35475/callback?error=access_denied&state=claude-state",
			),
		] {
			let c = challenge(harness);
			assert_eq!(validate_challenge(harness, &c).unwrap(), expected_state);
			assert!(validate_callback_url(&c, callback).is_ok());
		}
	}

	#[test]
	fn rejects_untrusted_origins_mismatched_redirects_and_token_callbacks() {
		let google = challenge(Harness::Antigravity);
		assert!(validate_challenge(Harness::Codex, &google).is_err());

		let mut evil_origin = google.clone();
		evil_origin.authorization_url = evil_origin
			.authorization_url
			.replace("accounts.google.com", "evil.example");
		assert!(validate_challenge(Harness::Antigravity, &evil_origin).is_err());

		for bad in [
			"https://localhost:38331/auth/callback?code=c&state=google-state",
			"http://127.0.0.1:38331/auth/callback?code=c&state=google-state",
			"http://localhost:38332/auth/callback?code=c&state=google-state",
			"http://localhost:38331/other?code=c&state=google-state",
			"http://localhost:38331/auth/callback?code=c&state=wrong",
			"http://localhost:38331/auth/callback?code=c&error=access_denied&state=google-state",
			"http://localhost:38331/auth/callback?state=google-state",
			"http://localhost:38331/auth/callback?code=c&state=google-state&access_token=bad",
			"http://localhost:38331/auth/callback?code=c&state=google-state#frag",
		] {
			assert!(validate_callback_url(&google, bad).is_err(), "{bad}");
		}
	}
}
