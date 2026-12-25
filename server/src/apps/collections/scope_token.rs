//! Signed bearer tokens carrying scoped App API authority (#1866 d16, d19).
//!
//! Mints and verifies `aidash_app_<payload>.<mac>` tokens signed with an
//! HMAC-SHA256 key derived from `Config::transaction_seed_key`. Viewer Tokens
//! (#1658) and Script call tokens (#1657) reuse this exact authorization path.
use crate::{Error, Result, authorization::identity::SubjectIdentity, federation::Federation};
use aidash_domain::{
	app_api::{AppCallerKind, AppCallerScope, AppTokenClaims},
	registry::EntityRef,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use uuid::Uuid;

pub const TOKEN_PREFIX: &str = "aidash_app_";
const KEY_LABEL: &[u8] = b"aidash/app-api-scope-token/1";
const PERSON_KEY_LABEL: &[u8] = b"aidash/app-person-key/1";
const MAX_TOKEN_BYTES: usize = 64 * 1024;

type HmacSha256 = Hmac<Sha256>;

/// The key of the App API tokens alone. A gateway apart from the server gets this
/// one, not `core.secret_key`, which protects more than these tokens.
pub const DEDICATED_KEY: &str = "AIDASH_APP_API_TOKEN_KEY";
const DEDICATED_KEY_BYTES: usize = 32;

/// Derives the HMAC-SHA256 signing key from [`DEDICATED_KEY`], or from a 32-byte
/// seed key where the Deployment sets none.
pub fn signing_key_from_seed(seed: &[u8]) -> Result<[u8; 32]> {
	signing_key_of(std::env::var(DEDICATED_KEY).ok().as_deref(), seed)
}

/// Says at startup why a gateway apart from the server would refuse every app.
pub fn warn_without_dedicated_key() {
	if std::env::var_os(DEDICATED_KEY).is_none_or(|key| key.is_empty()) {
		tracing::warn!(
			"{DEDICATED_KEY} is not set: App API tokens hold only if this process has the server's core.secret_key"
		);
	}
}

fn signing_key_of(dedicated: Option<&str>, seed: &[u8]) -> Result<[u8; 32]> {
	let seed = match dedicated.map(str::trim).filter(|key| !key.is_empty()) {
		Some(key) if key.len() < DEDICATED_KEY_BYTES => {
			return Err(Error::Invalid(format!(
				"{DEDICATED_KEY} must have at least {DEDICATED_KEY_BYTES} bytes"
			)));
		}
		Some(key) => key.as_bytes(),
		None => seed,
	};
	if seed.is_empty() {
		return Err(Error::Unavailable(
			"App API token signing key is not configured".into(),
		));
	}
	let mut mac = HmacSha256::new_from_slice(seed)
		.map_err(|_| Error::Invalid("invalid signing key".into()))?;
	mac.update(KEY_LABEL);
	Ok(mac.finalize().into_bytes().into())
}

fn signing_key(f: &Federation) -> Result<[u8; 32]> {
	signing_key_from_seed(&f.config.transaction_seed_key)
}

/// The key that `app`, in whatever version, gets while it acts for this person.
pub fn person_key(f: &Federation, person: &SubjectIdentity, app: &EntityRef) -> Result<String> {
	person_key_of(&signing_key(f)?, &person.tenant, &person.subject, &app.id)
}

fn person_key_of(key: &[u8], tenant: &str, subject: &str, app_id: &str) -> Result<String> {
	let mut mac = HmacSha256::new_from_slice(key)
		.map_err(|_| Error::Invalid("invalid signing key".into()))?;
	mac.update(PERSON_KEY_LABEL);
	mac.update(&serde_json::to_vec(&(tenant, subject, app_id))?);
	Ok(URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes()))
}

/// Returns whether a bearer token uses the App API scoped-token format.
pub fn recognizes(token: &str) -> bool {
	token.starts_with(TOKEN_PREFIX)
}

fn valid_caller(claims: &AppTokenClaims) -> bool {
	if claims.tenant.trim().is_empty() || claims.subject.trim().is_empty() {
		return false;
	}
	match claims.caller_kind {
		AppCallerKind::BrowserSession => false,
		AppCallerKind::ViewerToken => {
			claims.app_version_id.is_some()
				&& claims.app.is_some()
				&& claims.node.is_none()
				&& claims.invocation_id.is_none()
				&& claims
					.placement
					.as_ref()
					.and_then(|scope| scope.placement_id())
					.is_some() && claims.run_id.is_none()
				&& claims.run_task_id.is_none()
				&& claims.duty_id.is_none()
				&& claims.script_tool_version.is_none()
		}
		AppCallerKind::ScriptRun => {
			claims.run_id.is_some()
				&& claims.node.is_some()
				&& claims.invocation_id.is_some()
				&& claims
					.script_tool_version
					.as_ref()
					.is_some_and(|version| !version.trim().is_empty())
		}
		AppCallerKind::InlineScript => {
			claims.run_id.is_some()
				&& claims.node.is_some()
				&& claims.invocation_id.is_none()
				&& claims.script_tool_version.is_none()
		}
	}
}

/// Mints a signed bearer token using an already-derived signing key.
pub fn mint_with_key(key: &[u8], claims: &AppTokenClaims) -> Result<String> {
	if key.is_empty() {
		return Err(Error::Unavailable(
			"App API token signing key is not configured".into(),
		));
	}
	if !valid_caller(claims) {
		return Err(Error::Invalid("Invalid App API bearer caller scope".into()));
	}
	let payload = serde_json::to_vec(claims)?;
	let mut mac = HmacSha256::new_from_slice(key)
		.map_err(|_| Error::Invalid("invalid signing key".into()))?;
	mac.update(&payload);
	let tag = mac.finalize().into_bytes();
	let encoded_payload = URL_SAFE_NO_PAD.encode(&payload);
	let encoded_tag = URL_SAFE_NO_PAD.encode(tag);
	let token = format!("{TOKEN_PREFIX}{encoded_payload}.{encoded_tag}");
	if token.len() > MAX_TOKEN_BYTES {
		return Err(Error::Invalid("App API token exceeds maximum size".into()));
	}
	Ok(token)
}

/// Mints a signed bearer token carrying the caller's Placement and Declared Effects.
pub fn mint(f: &Federation, claims: &AppTokenClaims) -> Result<String> {
	let key = signing_key(f)?;
	mint_with_key(&key, claims)
}

/// Verifies signature and expiration at `now_ts`, returning the raw [`AppTokenClaims`].
pub fn verify_claims_at(key: &[u8], token: &str, now_ts: i64) -> Result<AppTokenClaims> {
	if key.is_empty() {
		return Err(Error::Unavailable(
			"App API token signing key is not configured".into(),
		));
	}
	if token.len() > MAX_TOKEN_BYTES {
		return Err(Error::Unauthorized);
	}
	let Some(rest) = token.strip_prefix(TOKEN_PREFIX) else {
		return Err(Error::Unauthorized);
	};
	let Some((encoded_payload, encoded_tag)) = rest.split_once('.') else {
		return Err(Error::Unauthorized);
	};
	if encoded_tag.contains('.') {
		return Err(Error::Unauthorized);
	}
	let payload = URL_SAFE_NO_PAD
		.decode(encoded_payload)
		.map_err(|_| Error::Unauthorized)?;
	let tag = URL_SAFE_NO_PAD
		.decode(encoded_tag)
		.map_err(|_| Error::Unauthorized)?;
	let mut mac = HmacSha256::new_from_slice(key).map_err(|_| Error::Unauthorized)?;
	mac.update(&payload);
	mac.verify_slice(&tag).map_err(|_| Error::Unauthorized)?;

	let claims: AppTokenClaims =
		serde_json::from_slice(&payload).map_err(|_| Error::Unauthorized)?;
	if !valid_caller(&claims) {
		return Err(Error::Unauthorized);
	}
	if claims.exp <= now_ts {
		return Err(Error::Unauthorized);
	}
	Ok(claims)
}

/// Verifies signature and expiration using an already-derived signing key.
pub fn verify_with_key(key: &[u8], token: &str) -> Result<(SubjectIdentity, AppCallerScope)> {
	let claims = verify_claims_at(key, token, Utc::now().timestamp())?;
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: Uuid::nil(),
		tenant: claims.tenant.clone(),
		subject: claims.subject.clone(),
	};
	let scope = claims.into_scope();
	Ok((identity, scope))
}

/// Verifies signature and expiration, returning the acting subject identity and caller scope.
pub fn verify(f: &Federation, token: &str) -> Result<(SubjectIdentity, AppCallerScope)> {
	let key = signing_key(f)?;
	verify_with_key(&key, token)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_person_key_belongs_to_one_person_and_one_app() {
		let key =
			|key: &[u8], tenant, subject, app| person_key_of(key, tenant, subject, app).unwrap();
		let bob = key(&[1; 32], "acme", "bob", "aidash.reports");
		assert_eq!(URL_SAFE_NO_PAD.decode(&bob).unwrap().len(), 32);
		assert_eq!(bob, key(&[1; 32], "acme", "bob", "aidash.reports"));
		for other in [
			key(&[2; 32], "acme", "bob", "aidash.reports"),
			key(&[1; 32], "other", "bob", "aidash.reports"),
			key(&[1; 32], "acme", "carol", "aidash.reports"),
			key(&[1; 32], "acme", "bob", "aidash.collection-view"),
		] {
			assert_ne!(bob, other);
		}
	}

	#[test]
	fn a_dedicated_key_replaces_the_one_from_the_secret_key() {
		let own = "k".repeat(DEDICATED_KEY_BYTES);
		let dedicated = signing_key_of(Some(&own), &[1; 32]).unwrap();
		// The gateway has another secret key than the server, and that is no matter.
		assert_eq!(dedicated, signing_key_of(Some(&own), &[2; 32]).unwrap());
		assert_ne!(dedicated, signing_key_of(None, &[1; 32]).unwrap());
		assert_eq!(
			signing_key_of(Some(" "), &[1; 32]).unwrap(),
			signing_key_of(None, &[1; 32]).unwrap()
		);
		assert!(signing_key_of(Some("short"), &[1; 32]).is_err());
	}
}
