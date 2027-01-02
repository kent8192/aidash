//! OCI registry authentication (anonymous-first, WWW-Authenticate Bearer & Basic,
//! realm host verification against Connection destinations).

use crate::{Error, Result, response};
use aidash_application::{OutsideTx, upstream::Service};
use aidash_domain::ids::{ConnectionId, TenantId};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{Client, StatusCode, Url};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

const MAX_TOKEN_RESPONSE_BYTES: usize = 256 * 1024;

/// Resolved credential material for a dedicated `image_import` Connection.
#[derive(Clone)]
pub struct RegistrySecret {
	pub destinations: BTreeSet<String>,
	pub username: Option<String>,
	pub secret: SecretString,
}

impl RegistrySecret {
	pub fn basic_header(&self, override_username: Option<&str>) -> String {
		let user = override_username
			.or(self.username.as_deref())
			.unwrap_or("oauth2");
		let raw = format!("{user}:{}", self.secret.expose_secret());
		format!("Basic {}", STANDARD.encode(raw.as_bytes()))
	}
}

/// Port implemented by the server to resolve an active `image_import`-only Connection's
/// credential and allowed destination hosts.
#[async_trait]
pub trait RegistryCredentialSource: Send + Sync {
	async fn resolve(
		&self,
		outside: &mut OutsideTx,
		tenant_id: TenantId,
		connection_id: ConnectionId,
	) -> Result<RegistrySecret>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthChallenge {
	Bearer {
		realm: String,
		service: Option<String>,
		scope: Option<String>,
	},
	Basic {
		realm: Option<String>,
	},
}

/// Parse an HTTP `WWW-Authenticate` header from an OCI registry 401 response.
pub fn parse_www_authenticate(header: &str) -> Option<AuthChallenge> {
	let trimmed = header.trim();
	let (scheme, rest) = trimmed
		.split_once(char::is_whitespace)
		.map(|(s, r)| (s.trim(), r.trim()))
		.unwrap_or((trimmed, ""));
	let params = parse_auth_params(rest);
	if scheme.eq_ignore_ascii_case("Bearer") {
		let realm = params.get("realm")?.clone();
		Some(AuthChallenge::Bearer {
			realm,
			service: params.get("service").cloned(),
			scope: params.get("scope").cloned(),
		})
	} else if scheme.eq_ignore_ascii_case("Basic") {
		Some(AuthChallenge::Basic {
			realm: params.get("realm").cloned(),
		})
	} else {
		None
	}
}

fn parse_auth_params(input: &str) -> BTreeMap<String, String> {
	let mut out = BTreeMap::new();
	let mut rest = input.trim();
	while !rest.is_empty() {
		let Some((k, after_eq)) = rest.split_once('=') else {
			break;
		};
		let key = k.trim().trim_start_matches(',').trim().to_ascii_lowercase();
		let after_eq = after_eq.trim_start();
		if let Some(quoted) = after_eq.strip_prefix('"') {
			let mut value = String::new();
			let mut chars = quoted.chars();
			let mut escaped = false;
			let mut consumed = 0;
			for ch in chars.by_ref() {
				consumed += ch.len_utf8();
				if escaped {
					value.push(ch);
					escaped = false;
				} else if ch == '\\' {
					escaped = true;
				} else if ch == '"' {
					break;
				} else {
					value.push(ch);
				}
			}
			out.insert(key, value);
			rest = quoted[consumed..]
				.trim_start()
				.trim_start_matches(',')
				.trim();
		} else {
			let (val, next) = after_eq.split_once(',').unwrap_or((after_eq, ""));
			out.insert(key, val.trim().to_owned());
			rest = next.trim();
		}
	}
	out
}

#[derive(Deserialize)]
struct TokenReply {
	#[serde(default)]
	token: Option<String>,
	#[serde(default)]
	access_token: Option<String>,
}

/// Exchange an OCI Bearer `WWW-Authenticate` challenge for a Bearer token.
///
/// If `secret` is `None`, attempts an anonymous token pull (Docker Hub / GHCR public repos).
/// If `secret` is `Some`, verifies that `realm`'s host is permitted by `secret.destinations`
/// BEFORE attaching Basic credentials, so a malicious registry cannot redirect credentials to
/// another host.
pub async fn fetch_bearer_token(
	client: &Client,
	allow_http: bool,
	realm: &str,
	service: Option<&str>,
	scope: Option<&str>,
	secret: Option<&RegistrySecret>,
	username: Option<&str>,
) -> Result<String> {
	let mut url = Url::parse(realm)
		.map_err(|_| Error::Invalid("Registry authentication realm is not a valid URL".into()))?;
	if url.scheme() != "https" && !(allow_http && url.scheme() == "http") {
		return Err(Error::Invalid(
			"Registry authentication realm must use HTTPS".into(),
		));
	}
	if !url.username().is_empty() || url.password().is_some() {
		return Err(Error::Invalid(
			"Registry authentication realm must not include credentials".into(),
		));
	}
	let realm_host = url
		.host_str()
		.ok_or_else(|| Error::Invalid("Registry authentication realm has no host".into()))?
		.to_ascii_lowercase();
	if let Some(sec) = secret
		&& !sec.destinations.contains(&realm_host)
	{
		return Err(Error::Invalid(format!(
			"Registry auth realm host {realm_host} is not allowed by the Connection's destinations"
		)));
	}
	{
		let mut pairs = url.query_pairs_mut();
		if let Some(svc) = service {
			pairs.append_pair("service", svc);
		}
		if let Some(sc) = scope {
			pairs.append_pair("scope", sc);
		}
	}
	let mut req = client.get(url);
	if let Some(sec) = secret {
		req = req.header("authorization", sec.basic_header(username));
	}
	let reply = req.send().await.map_err(crate::keyless::send_error)?;
	let status = reply.status();
	if !status.is_success() {
		if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
			return Err(Error::Unauthorized);
		}
		return Err(Error::upstream(
			Service::Web,
			"fetch registry token",
			format!("registry token endpoint answered {status}"),
		));
	}
	let body: TokenReply = response::json(reply, MAX_TOKEN_RESPONSE_BYTES).await?;
	body.token
		.or(body.access_token)
		.filter(|t| !t.is_empty())
		.ok_or_else(|| {
			Error::upstream(
				Service::Web,
				"fetch registry token",
				"token endpoint omitted token field",
			)
		})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_bearer_and_basic_challenges() {
		let bearer = parse_www_authenticate(
			r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull""#,
		)
		.unwrap();
		assert_eq!(
			bearer,
			AuthChallenge::Bearer {
				realm: "https://auth.docker.io/token".into(),
				service: Some("registry.docker.io".into()),
				scope: Some("repository:library/alpine:pull".into()),
			}
		);

		let basic = parse_www_authenticate(r#"Basic realm="Registry""#).unwrap();
		assert_eq!(
			basic,
			AuthChallenge::Basic {
				realm: Some("Registry".into()),
			}
		);
	}
}
