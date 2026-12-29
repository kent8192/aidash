// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! GCIP authenticates Cloud and Dedicated users. Custom claims grant no access.
use aidash_domain::identity::dashboard::{AccountState, SignIn};
use aidash_integrations::jwks::HttpSigningKeys;
use aidash_integrations::jwks::SigningKeys;
use aidash_integrations::{Error, Result};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, Validation, decode, decode_header};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};
use tokio::sync::OnceCell;

pub const JWKS_URL: &str =
	"https://www.googleapis.com/service_accounts/v1/jwk/securetoken@system.gserviceaccount.com";
pub const AUTH_CLOCK_SKEW_SECONDS: i64 = 30;

/// A user in two GCIP pools has two independent identities.
pub fn issuer(project: &str, pool: &str) -> String {
	format!("https://securetoken.google.com/{project}/tenants/{pool}")
}

/// Whether `issuer` is a GCIP issuer of any project, configured or not.
pub fn is_issuer(issuer: &str) -> bool {
	issuer.starts_with("https://securetoken.google.com/")
}

/// The GCIP pool named by this issuer for the configured project.
pub fn pool<'a>(project: &str, issuer: &'a str) -> Option<&'a str> {
	issuer
		.strip_prefix("https://securetoken.google.com/")?
		.strip_prefix(project)?
		.strip_prefix("/tenants/")
		.filter(|pool| !pool.is_empty() && !pool.contains('/'))
}
const IO_TIMEOUT: Duration = Duration::from_secs(10);

async fn bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
	let mut bytes = Vec::new();
	while let Some(chunk) = response.chunk().await.map_err(|_| {
		Error::upstream(
			aidash_application::upstream::Service::IdentityPlatform,
			"call",
			"GCIP response unavailable",
		)
	})? {
		if bytes.len() + chunk.len() > 1_048_576 {
			return Err(Error::upstream(
				aidash_application::upstream::Service::IdentityPlatform,
				"call",
				"GCIP response too large",
			));
		}
		bytes.extend_from_slice(&chunk);
	}
	Ok(bytes)
}

#[derive(Deserialize)]
struct FirebaseClaims {
	#[serde(rename = "tenant")]
	pool: String,
	sign_in_provider: String,
}
#[derive(Deserialize)]
struct Claims {
	sub: String,
	iat: i64,
	exp: i64,
	auth_time: i64,
	firebase: FirebaseClaims,
	#[serde(default)]
	email_verified: bool,
	email: Option<String>,
	name: Option<String>,
}
pub struct TokenVerifier {
	pub project: String,
	pub keys: Arc<dyn SigningKeys>,
}
impl TokenVerifier {
	/// The pool is selected by a browser-bound server transaction, never by
	/// the token. Returns the sign-in and the sign-in method the token names.
	pub async fn verify(
		&self,
		token: &str,
		pool: &str,
		started: DateTime<Utc>,
	) -> Result<(SignIn, String)> {
		if token.len() > 16_384 {
			return Err(Error::Unauthorized);
		}
		let header = decode_header(token).map_err(|_| Error::Unauthorized)?;
		if header.alg != Algorithm::RS256 {
			return Err(Error::Unauthorized);
		}
		let kid = header
			.kid
			.filter(|kid| !kid.is_empty() && kid.len() <= 256)
			.ok_or(Error::Unauthorized)?;
		let key = self.keys.key(&kid).await?;
		let mut validation = Validation::new(Algorithm::RS256);
		validation.set_issuer(&[format!("https://securetoken.google.com/{}", self.project)]);
		validation.set_audience(&[&self.project]);
		validation.set_required_spec_claims(&["iss", "aud", "exp", "iat", "sub"]);
		validation.leeway = 0;
		let claims = decode::<Claims>(token, &key, &validation)
			.map_err(|_| Error::Unauthorized)?
			.claims;
		let now = Utc::now().timestamp();
		if claims.sub.is_empty()
			|| claims.sub.len() > 128
			|| claims.firebase.pool != pool
			|| claims.iat > now + AUTH_CLOCK_SKEW_SECONDS
			|| claims.exp <= claims.iat
			|| claims.auth_time > now + AUTH_CLOCK_SKEW_SECONDS
			|| claims.auth_time < started.timestamp() - AUTH_CLOCK_SKEW_SECONDS
			|| claims.auth_time > claims.iat + AUTH_CLOCK_SKEW_SECONDS
			|| (claims.firebase.sign_in_provider == "password" && !claims.email_verified)
		{
			return Err(Error::Unauthorized);
		}
		let auth_time = DateTime::from_timestamp(claims.auth_time, 0).ok_or(Error::Unauthorized)?;
		let verified_email = claims
			.email
			.filter(|email| claims.email_verified && !email.is_empty() && email.len() <= 320);
		let display_name = claims
			.name
			.filter(|name| !name.is_empty() && name.len() <= 512);
		Ok((
			SignIn {
				issuer: issuer(&self.project, pool),
				subject: claims.sub,
				auth_time,
				verified_email,
				display_name,
			},
			claims.firebase.sign_in_provider,
		))
	}
}

#[async_trait]
pub trait AccessToken: Send + Sync {
	async fn token(&self) -> Result<String>;
}
#[derive(Default)]
pub struct ApplicationDefaultCredentials {
	provider: OnceCell<Arc<dyn gcp_auth::TokenProvider>>,
}
#[async_trait]
impl AccessToken for ApplicationDefaultCredentials {
	async fn token(&self) -> Result<String> {
		let provider = self
			.provider
			.get_or_try_init(|| async {
				gcp_auth::provider().await.map_err(|_| {
					Error::upstream(
						aidash_application::upstream::Service::IdentityPlatform,
						"call",
						"GCIP credentials unavailable",
					)
				})
			})
			.await?;
		let token = provider
			.token(&["https://www.googleapis.com/auth/identitytoolkit"])
			.await
			.map_err(|_| {
				Error::upstream(
					aidash_application::upstream::Service::IdentityPlatform,
					"call",
					"GCIP credentials unavailable",
				)
			})?;
		Ok(token.as_str().to_owned())
	}
}

pub struct AccountLookup {
	pub client: reqwest::Client,
	pub project: String,
	pub endpoint: String,
	pub credentials: Arc<dyn AccessToken>,
}
#[derive(Deserialize)]
struct Lookup {
	#[serde(default)]
	users: Vec<User>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct User {
	local_id: String,
	#[serde(default)]
	disabled: bool,
	valid_since: Option<String>,
	#[serde(rename = "tenantId")]
	pool_id: Option<String>,
}
#[async_trait]
pub trait AccountStatus: Send + Sync {
	async fn lookup(&self, issuer: &str, subject: &str) -> Result<AccountState>;
}

fn lookup_unavailable() -> Error {
	Error::upstream(
		aidash_application::upstream::Service::IdentityPlatform,
		"call",
		"GCIP account status unavailable",
	)
}

#[async_trait]
impl AccountStatus for AccountLookup {
	async fn lookup(&self, issuer: &str, subject: &str) -> Result<AccountState> {
		let pool = pool(&self.project, issuer).ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::WrongScope,
		))?;
		tokio::time::timeout(IO_TIMEOUT, async {
			let token = self.credentials.token().await?;
			let mut url = reqwest::Url::parse(&self.endpoint)
				.map_err(|_| Error::Invalid("invalid GCIP API endpoint".into()))?;
			url.path_segments_mut()
				.map_err(|_| Error::Invalid("invalid GCIP API endpoint".into()))?
				.extend([
					"v1",
					"projects",
					&self.project,
					"tenants",
					pool,
					"accounts:lookup",
				]);
			let response = self
				.client
				.post(url)
				.bearer_auth(token)
				.json(&serde_json::json!({"localId":[subject]}))
				.timeout(IO_TIMEOUT)
				.send()
				.await
				.map_err(|_| lookup_unavailable())?;
			if !response.status().is_success() {
				return Err(lookup_unavailable());
			}
			let lookup: Lookup = serde_json::from_slice(&bounded_body(response).await?)
				.map_err(|_| lookup_unavailable())?;
			if lookup.users.is_empty() {
				return Ok(AccountState {
					disabled: true,
					valid_since: None,
				});
			}
			if lookup.users.len() != 1 {
				return Err(lookup_unavailable());
			}
			let user = &lookup.users[0];
			if user.local_id != subject || user.pool_id.as_deref().is_some_and(|id| id != pool) {
				return Err(lookup_unavailable());
			}
			let valid_since = user
				.valid_since
				.as_deref()
				.map(|value| {
					value
						.parse::<i64>()
						.ok()
						.and_then(|value| DateTime::from_timestamp(value, 0))
						.ok_or_else(lookup_unavailable)
				})
				.transpose()?;
			Ok(AccountState {
				disabled: user.disabled,
				valid_since,
			})
		})
		.await
		.map_err(|_| lookup_unavailable())?
	}
}

/// Shared by HTTP exchanges and account refresh. Tests replace either transport.
pub struct Services {
	pub verifier: TokenVerifier,
	pub status: Arc<dyn AccountStatus>,
}
impl Services {
	pub fn new(project: String, client: reqwest::Client) -> Self {
		Self {
			verifier: TokenVerifier {
				project: project.clone(),
				keys: Arc::new(HttpSigningKeys::new(client.clone(), JWKS_URL.into())),
			},
			status: Arc::new(AccountLookup {
				client,
				project,
				endpoint: "https://identitytoolkit.googleapis.com".into(),
				credentials: Arc::new(ApplicationDefaultCredentials::default()),
			}),
		}
	}
}

#[cfg(test)]
mod tests;
