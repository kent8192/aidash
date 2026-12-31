// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! How a broker proves to the server who it is: with an ID token that Google signs for the
//! broker's own service account. No secret is shared, so none is stored, handed out or
//! replaced (ADR 0005).
use super::bounded_body;
use aidash_capability::SignError;
use aidash_integrations::{Error, Result, jwks::SigningKeys};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use jsonwebtoken::{Algorithm, Validation, decode, decode_header};
use secrecy::SecretString;
use serde::Deserialize;
use std::{collections::BTreeSet, sync::Arc, time::Duration};
use tokio::{sync::Mutex, time::Instant};

/// Where a broker asks whether a credential may still be used. With the public address of the
/// server in front it is also the audience of the token.
pub const RUN_ACTIVE: &str = "/internal/broker/run-active";
pub const SIGNING_KEYS: &str = "https://www.googleapis.com/oauth2/v3/certs";
const ISSUER: &str = "https://accounts.google.com";
const TOKEN_LIMIT: usize = 16_384;
/// A token is renewed this long before it ends.
const MARGIN: i64 = 60;

/// ID tokens of this service for one receiver. An OAuth access token to Google Cloud is another
/// thing and must never be sent to that receiver.
#[async_trait]
pub trait IdentityTokenSource: Send + Sync {
	async fn token(&self) -> std::result::Result<SecretString, SignError>;
}

pub struct MetadataIdentitySource {
	client: reqwest::Client,
	url: reqwest::Url,
	cached: Mutex<Option<(SecretString, Instant)>>,
}

impl MetadataIdentitySource {
	pub fn new(audience: &str) -> std::result::Result<Self, SignError> {
		Self::at("http://metadata.google.internal", audience)
	}

	fn at(metadata: &str, audience: &str) -> std::result::Result<Self, SignError> {
		Ok(Self {
			client: reqwest::Client::builder()
				.no_proxy()
				.redirect(reqwest::redirect::Policy::none())
				.timeout(Duration::from_secs(2))
				.build()
				.map_err(|_| SignError)?,
			url: reqwest::Url::parse_with_params(
				&format!(
					"{metadata}/computeMetadata/v1/instance/service-accounts/default/identity"
				),
				[("audience", audience), ("format", "full")],
			)
			.map_err(|_| SignError)?,
			cached: Mutex::new(None),
		})
	}
}

#[async_trait]
impl IdentityTokenSource for MetadataIdentitySource {
	async fn token(&self) -> std::result::Result<SecretString, SignError> {
		let mut cached = self.cached.lock().await;
		if let Some((token, renewal)) = &*cached
			&& *renewal > Instant::now()
		{
			return Ok(token.clone());
		}
		let response = self
			.client
			.get(self.url.clone())
			.header("Metadata-Flavor", "Google")
			.send()
			.await
			.map_err(|_| SignError)?;
		if response
			.headers()
			.get("Metadata-Flavor")
			.and_then(|value| value.to_str().ok())
			!= Some("Google")
		{
			return Err(SignError);
		}
		let body = bounded_body(response, TOKEN_LIMIT).await?;
		let token = std::str::from_utf8(&body).map_err(|_| SignError)?.trim();
		let left = expires_at(token).ok_or(SignError)? - Utc::now().timestamp();
		if left <= 0 {
			return Err(SignError);
		}
		let token = SecretString::from(token.to_owned());
		*cached = u64::try_from(left - MARGIN)
			.ok()
			.map(|left| (token.clone(), Instant::now() + Duration::from_secs(left)));
		Ok(token)
	}
}

/// Only to know when to renew: who receives the token checks it.
fn expires_at(token: &str) -> Option<i64> {
	#[derive(Deserialize)]
	struct Expiry {
		exp: i64,
	}
	let payload = token.split('.').nth(1)?;
	let payload = URL_SAFE_NO_PAD.decode(payload).ok()?;
	Some(serde_json::from_slice::<Expiry>(&payload).ok()?.exp)
}

/// The brokers that may ask one server.
pub struct BrokerCallers {
	audience: String,
	accounts: BTreeSet<String>,
	keys: Arc<dyn SigningKeys>,
}

impl BrokerCallers {
	/// `server` is the public address of the server, `accounts` are the e-mail addresses of
	/// the service accounts that its brokers run as.
	pub fn new(
		server: &str,
		accounts: impl IntoIterator<Item = String>,
		keys: Arc<dyn SigningKeys>,
	) -> Result<Self> {
		let accounts = BTreeSet::from_iter(accounts);
		if accounts.is_empty()
			|| accounts
				.iter()
				.any(|account| !account.ends_with(".iam.gserviceaccount.com"))
		{
			return Err(Error::Invalid(
				"a broker needs the e-mail address of its service account".into(),
			));
		}
		let origin = server.trim_end_matches('/');
		if !origin
			.strip_prefix("https://")
			.is_some_and(|host| !host.is_empty() && !host.contains(['/', '?', '#', '@']))
		{
			return Err(Error::Invalid(
				"brokers reach the server only at a public HTTPS address".into(),
			));
		}
		Ok(Self {
			audience: format!("{origin}{RUN_ACTIVE}"),
			accounts,
			keys,
		})
	}

	pub async fn verify(&self, token: &str) -> Result<()> {
		#[derive(Deserialize)]
		struct Claims {
			iat: i64,
			email: String,
			email_verified: bool,
		}
		if token.len() > TOKEN_LIMIT {
			return Err(Error::Unauthorized);
		}
		let header = decode_header(token).map_err(|_| Error::Unauthorized)?;
		if header.alg != Algorithm::RS256 {
			return Err(Error::Unauthorized);
		}
		let key = self
			.keys
			.key(&header.kid.ok_or(Error::Unauthorized)?)
			.await?;
		let mut validation = Validation::new(Algorithm::RS256);
		validation.set_issuer(&[ISSUER]);
		validation.set_audience(&[&self.audience]);
		validation.set_required_spec_claims(&["iss", "aud", "exp", "sub"]);
		validation.leeway = 0;
		let claims = decode::<Claims>(token, &key, &validation)
			.map_err(|_| Error::Unauthorized)?
			.claims;
		if claims.iat > Utc::now().timestamp() + crate::gcip::AUTH_CLOCK_SKEW_SECONDS
			|| !claims.email_verified
			|| !self.accounts.contains(&claims.email)
		{
			return Err(Error::Unauthorized);
		}
		Ok(())
	}
}

#[cfg(test)]
#[path = "caller/tests.rs"]
mod tests;
