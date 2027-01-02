//! OIDC discovery and signed token verification are external adapters.
use crate::{Error, Result};
use aidash_application::{
	OutsideTx,
	sign_in::{Pending, Started, Verified, Verifier},
	upstream::Service,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use openidconnect::{
	AuthType, AuthorizationCode, ClientId, ClientSecret, IssuerUrl, Nonce, PkceCodeVerifier,
	RedirectUrl, TokenResponse,
	core::{CoreClient, CoreProviderMetadata},
};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, sync::OnceLock, time::Instant};
use tokio::sync::Mutex;

const DISCOVERY_CACHE_SECONDS: u64 = 300;
const JWKS_CACHE_SECONDS: u64 = 300;
const UNKNOWN_KID_REFRESH_SECONDS: u64 = 30;
type DiscoveryCache = Mutex<HashMap<String, (Instant, CoreProviderMetadata)>>;
static DISCOVERY_CACHE: OnceLock<DiscoveryCache> = OnceLock::new();
type JwksCache = Mutex<HashMap<String, (Instant, JwkSet)>>;
static JWKS_CACHE: OnceLock<JwksCache> = OnceLock::new();

/// Connection settings contain secrets and deliberately omit Debug.
#[derive(Clone)]
pub struct Settings {
	pub issuer: String,
	pub client_id: String,
	pub client_secret: String,
}

pub struct PendingLogin<'a> {
	pub callback_uri: &'a str,
	pub pkce_verifier: &'a str,
	pub nonce: &'a str,
}

#[derive(Deserialize)]
struct GoogleTokenResponse {
	id_token: String,
}
#[derive(Deserialize)]
struct GoogleClaims {
	sub: String,
	nonce: String,
	iat: i64,
	auth_time: Option<i64>,
	sid: Option<String>,
	#[serde(default)]
	email_verified: bool,
	email: Option<String>,
	name: Option<String>,
}

fn oidc_http_client() -> Result<openidconnect::reqwest::Client> {
	openidconnect::reqwest::Client::builder()
		.redirect(openidconnect::reqwest::redirect::Policy::none())
		.user_agent(crate::USER_AGENT)
		.timeout(std::time::Duration::from_secs(10))
		.build()
		.map_err(|_| {
			Error::upstream(
				Service::Oidc,
				"reach OpenID Connect provider",
				"OIDC client unavailable",
			)
		})
}

pub async fn provider_metadata(issuer: &str) -> Result<CoreProviderMetadata> {
	let cache = DISCOVERY_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
	let mut entries = cache.lock().await;
	if let Some((fetched_at, metadata)) = entries.get(issuer)
		&& fetched_at.elapsed().as_secs() < DISCOVERY_CACHE_SECONDS
	{
		return Ok(metadata.clone());
	}
	let issuer_url = IssuerUrl::new(issuer.to_owned())
		.map_err(|_| Error::Invalid("invalid OIDC issuer".into()))?;
	let metadata = CoreProviderMetadata::discover_async(issuer_url, &oidc_http_client()?)
		.await
		.map_err(|_| {
			Error::upstream(
				Service::Oidc,
				"reach OpenID Connect provider",
				"OIDC discovery unavailable",
			)
		})?;
	entries.insert(issuer.to_owned(), (Instant::now(), metadata.clone()));
	Ok(metadata)
}

pub async fn logout_decoding_key(
	client: &reqwest::Client,
	issuer: &str,
	kid: &str,
) -> Result<DecodingKey> {
	let cache = JWKS_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
	let mut entries = cache.lock().await;
	if let Some((fetched_at, keys)) = entries.get(issuer) {
		let age = fetched_at.elapsed().as_secs();
		if age < JWKS_CACHE_SECONDS && keys.find(kid).is_some() {
			return decoding_key(keys, kid);
		}
		// An arbitrary kid must not force a provider request on every attempt.
		if age < UNKNOWN_KID_REFRESH_SECONDS {
			return Err(Error::Invalid("unknown logout signing key".into()));
		}
	}
	let metadata = provider_metadata(issuer).await?;
	let response = client
		.get(metadata.jwks_uri().url().as_str())
		.timeout(std::time::Duration::from_secs(10))
		.send()
		.await
		.map_err(|_| {
			Error::upstream(
				Service::Oidc,
				"reach OpenID Connect provider",
				"OIDC key set unavailable",
			)
		})?;
	if !response.status().is_success() {
		return Err(Error::upstream(
			Service::Oidc,
			"reach OpenID Connect provider",
			"OIDC key set unavailable",
		));
	}
	let body = crate::jwks::bounded_body(response).await?;
	let keys: JwkSet = serde_json::from_slice(&body).map_err(|_| {
		Error::upstream(
			Service::Oidc,
			"reach OpenID Connect provider",
			"OIDC key set unavailable",
		)
	})?;
	let result = decoding_key(&keys, kid);
	entries.insert(issuer.to_owned(), (Instant::now(), keys));
	result
}

fn decoding_key(keys: &JwkSet, kid: &str) -> Result<DecodingKey> {
	crate::jwks::key_from_set(keys, kid)
		.map_err(|_| Error::Invalid("invalid logout signing key".into()))
}

pub async fn exchange_identity(
	config: &Settings,
	metadata: CoreProviderMetadata,
	transaction: &PendingLogin<'_>,
	code: String,
) -> Result<(aidash_domain::identity::dashboard::SignIn, Option<String>)> {
	if metadata.issuer().as_str() != config.issuer {
		return Err(Error::Unauthorized);
	}
	if config.is_google() {
		return exchange_google_identity(config, &metadata, transaction, &code).await;
	}
	let http_client = oidc_http_client()?;
	let client = CoreClient::from_provider_metadata(
		metadata,
		ClientId::new(config.client_id.clone()),
		Some(ClientSecret::new(config.client_secret.clone())),
	)
	.set_redirect_uri(
		RedirectUrl::new(transaction.callback_uri.to_owned()).map_err(|_| Error::Unauthorized)?,
	);
	let client = client.set_auth_type(AuthType::BasicAuth);
	let token_response = client
		.exchange_code(AuthorizationCode::new(code))
		.map_err(|_| Error::Unauthorized)?
		.set_pkce_verifier(PkceCodeVerifier::new(transaction.pkce_verifier.to_owned()))
		.request_async(&http_client)
		.await
		.map_err(|_| Error::Unauthorized)?;
	let id_token = token_response.id_token().ok_or(Error::Unauthorized)?;
	let claims = id_token
		.claims(
			&client.id_token_verifier(),
			&Nonce::new(transaction.nonce.to_owned()),
		)
		.map_err(|_| Error::Unauthorized)?;
	let subject = claims.subject().as_str().to_owned();
	// The ID token has already passed the library's signature, issuer, audience,
	// time and nonce checks. Its optional provider sid is used only for scoped
	// back-channel session revocation, never for identity or authority.
	let id_token_text = id_token.to_string();
	let payload = id_token_text.split('.').nth(1).ok_or(Error::Unauthorized)?;
	let payload = URL_SAFE_NO_PAD
		.decode(payload)
		.map_err(|_| Error::Unauthorized)?;
	let payload: Value = serde_json::from_slice(&payload).map_err(|_| Error::Unauthorized)?;
	let provider_sid = payload
		.get("sid")
		.and_then(Value::as_str)
		.map(str::to_owned);
	let verified_email = payload
		.get("email")
		.and_then(Value::as_str)
		.filter(|email| {
			payload.get("email_verified").and_then(Value::as_bool) == Some(true)
				&& !email.is_empty()
				&& email.len() <= 320
		})
		.map(str::to_owned);
	let display_name = payload
		.get("name")
		.and_then(Value::as_str)
		.filter(|name| !name.is_empty() && name.len() <= 512)
		.map(str::to_owned);
	Ok((
		aidash_domain::identity::dashboard::SignIn {
			issuer: config.issuer.clone(),
			subject,
			auth_time: claims.auth_time().unwrap_or_else(|| claims.issue_time()),
			verified_email,
			display_name,
		},
		provider_sid,
	))
}

async fn exchange_google_identity(
	config: &Settings,
	metadata: &CoreProviderMetadata,
	transaction: &PendingLogin<'_>,
	code: &str,
) -> Result<(aidash_domain::identity::dashboard::SignIn, Option<String>)> {
	// Google also issues `iss=accounts.google.com`, which the OIDC library's
	// URL-typed issuer cannot deserialize. Verify the original JWT with the
	// existing JWT library; never rewrite its signed payload.
	let response = oidc_http_client()?
		.post(
			metadata
				.token_endpoint()
				.as_ref()
				.ok_or(Error::Unauthorized)?
				.url()
				.clone(),
		)
		.form(&[
			("grant_type", "authorization_code"),
			("code", code),
			("client_id", config.client_id.as_str()),
			("client_secret", config.client_secret.as_str()),
			("redirect_uri", transaction.callback_uri),
			("code_verifier", transaction.pkce_verifier),
		])
		.send()
		.await
		.map_err(|_| Error::Unauthorized)?
		.error_for_status()
		.map_err(|_| Error::Unauthorized)?
		.bytes()
		.await
		.map_err(|_| Error::Unauthorized)?;
	let tokens: GoogleTokenResponse =
		serde_json::from_slice(&response).map_err(|_| Error::Unauthorized)?;
	let header = decode_header(&tokens.id_token).map_err(|_| Error::Unauthorized)?;
	let keys: JwkSet = serde_json::from_value(serde_json::to_value(metadata.jwks())?)?;
	let key = crate::jwks::key_from_set(&keys, header.kid.as_deref().ok_or(Error::Unauthorized)?)?;
	let mut validation = Validation::new(Algorithm::RS256);
	validation.set_issuer(&["https://accounts.google.com", "accounts.google.com"]);
	validation.set_audience(&[&config.client_id]);
	validation.set_required_spec_claims(&["iss", "aud", "exp", "sub"]);
	validation.leeway = 0;
	let claims = decode::<GoogleClaims>(&tokens.id_token, &key, &validation)
		.map_err(|_| Error::Unauthorized)?
		.claims;
	if !aidash_domain::configuration::same_secret(&claims.nonce, transaction.nonce) {
		return Err(Error::Unauthorized);
	}
	Ok((
		aidash_domain::identity::dashboard::SignIn {
			issuer: config.issuer.clone(),
			subject: claims.sub,
			auth_time: chrono::DateTime::from_timestamp(claims.auth_time.unwrap_or(claims.iat), 0)
				.ok_or(Error::Unauthorized)?,
			verified_email: claims
				.email
				.filter(|email| claims.email_verified && !email.is_empty() && email.len() <= 320),
			display_name: claims
				.name
				.filter(|name| !name.is_empty() && name.len() <= 512),
		},
		claims.sid,
	))
}

/// Verify the signed envelope before application-level logout claim rules.
pub async fn verified_logout(
	client: &reqwest::Client,
	issuer: &str,
	client_id: &str,
	token: &str,
) -> Result<Value> {
	if token.len() > 16_384 {
		return Err(Error::Invalid("invalid logout token".into()));
	}
	let header = decode_header(token).map_err(|_| Error::Invalid("invalid logout token".into()))?;
	if header.alg != Algorithm::RS256 {
		return Err(Error::Invalid(
			"unsupported logout signing algorithm".into(),
		));
	}
	let kid = header
		.kid
		.ok_or(Error::Invalid("logout token is missing a key ID".into()))?;
	if kid.is_empty() || kid.len() > 256 {
		return Err(Error::Invalid("invalid logout key ID".into()));
	}
	let decoding_key = logout_decoding_key(client, issuer, &kid).await?;
	let mut validation = Validation::new(Algorithm::RS256);
	validation.set_issuer(&[issuer]);
	validation.set_audience(&[client_id]);
	validation.set_required_spec_claims(&["iss", "aud", "iat", "exp"]);
	validation.leeway = 30;
	let claims = decode::<Value>(token, &decoding_key, &validation)
		.map_err(|_| Error::Invalid("invalid logout token".into()))?
		.claims;
	Ok(claims)
}

impl Settings {
	fn is_google(&self) -> bool {
		self.issuer == "https://accounts.google.com"
	}

	/// The browser secret stays in the login cookie. Only the state, nonce
	/// and S256 challenge travel to the issuer.
	pub async fn authorization_url(
		&self,
		callback: &url::Url,
		started: &Started,
	) -> Result<url::Url> {
		let metadata = provider_metadata(&self.issuer).await?;
		let mut url = metadata.authorization_endpoint().url().clone();
		url.query_pairs_mut()
			.append_pair("client_id", &self.client_id)
			.append_pair("response_type", "code")
			.append_pair("scope", "openid email profile")
			// sign_in::Service requires authentication during this login.
			.append_pair("max_age", "0")
			.append_pair("redirect_uri", callback.as_str())
			.append_pair("state", started.state.expose_secret())
			.append_pair("nonce", started.nonce.expose_secret())
			.append_pair("code_challenge", &started.pkce_challenge)
			.append_pair("code_challenge_method", "S256");
		Ok(url)
	}
}

#[async_trait::async_trait]
impl Verifier for Settings {
	/// sign_in::Service consumes the origin- and browser-bound exchange
	/// before this call. The provider cannot supply its own redirect or nonce.
	async fn verify(
		&self,
		outside: &mut OutsideTx,
		pending: &Pending,
		proof: &SecretString,
	) -> Result<Verified> {
		if pending.issuer != self.issuer || proof.expose_secret().is_empty() {
			return Err(Error::Unauthorized);
		}
		outside
			.exclusive(async || {
				let metadata = provider_metadata(&self.issuer).await?;
				let login = PendingLogin {
					callback_uri: pending.callback_uri.as_str(),
					pkce_verifier: pending.pkce_verifier.expose_secret(),
					nonce: pending.nonce.expose_secret(),
				};
				let (sign_in, provider_session) =
					exchange_identity(self, metadata, &login, proof.expose_secret().to_owned())
						.await?;
				Ok(Verified {
					sign_in,
					provider_session,
				})
			})
			.await
	}

	fn reports_status(&self, _: &str) -> bool {
		// Generic OIDC does not imply an out-of-band account status feed.
		false
	}
}

#[cfg(test)]
mod tests;
