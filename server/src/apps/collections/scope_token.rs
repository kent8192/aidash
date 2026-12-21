//! Signed bearer tokens carrying scoped App API authority (#1866 d16, d19).
//!
//! Mints and verifies `aidash_app_<payload>.<mac>` tokens signed with an
//! HMAC-SHA256 key derived from `Config::transaction_seed_key`. Viewer Tokens
//! (#1658) and Script call tokens (#1657) reuse this exact authorization path.
use crate::{Error, Result, authorization::identity::SubjectIdentity, federation::Federation};
use aidash_domain::app_api::{AppCallerKind, AppCallerScope, AppTokenClaims};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use uuid::Uuid;

pub const TOKEN_PREFIX: &str = "aidash_app_";
const KEY_LABEL: &[u8] = b"aidash/app-api-scope-token/1";
const MAX_TOKEN_BYTES: usize = 64 * 1024;

type HmacSha256 = Hmac<Sha256>;

fn signing_key(f: &Federation) -> Result<[u8; 32]> {
	let mut mac = HmacSha256::new_from_slice(&f.config.transaction_seed_key)
		.map_err(|_| Error::Invalid("invalid signing key".into()))?;
	mac.update(KEY_LABEL);
	Ok(mac.finalize().into_bytes().into())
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
				&& claims
					.script_tool_version
					.as_ref()
					.is_some_and(|version| !version.trim().is_empty())
		}
		AppCallerKind::InlineScript => {
			claims.run_id.is_some() && claims.script_tool_version.is_none()
		}
	}
}

/// Mints a signed bearer token carrying the caller's Placement and Declared Effects.
pub fn mint(f: &Federation, claims: &AppTokenClaims) -> Result<String> {
	if !valid_caller(claims) {
		return Err(Error::Invalid("Invalid App API bearer caller scope".into()));
	}
	let payload = serde_json::to_vec(claims)?;
	let key = signing_key(f)?;
	let mut mac = HmacSha256::new_from_slice(&key)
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

/// Verifies signature and expiration, returning the acting subject identity and caller scope.
pub fn verify(f: &Federation, token: &str) -> Result<(SubjectIdentity, AppCallerScope)> {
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
	let key = signing_key(f)?;
	let mut mac = HmacSha256::new_from_slice(&key).map_err(|_| Error::Unauthorized)?;
	mac.update(&payload);
	mac.verify_slice(&tag).map_err(|_| Error::Unauthorized)?;

	let claims: AppTokenClaims =
		serde_json::from_slice(&payload).map_err(|_| Error::Unauthorized)?;
	if !valid_caller(&claims) {
		return Err(Error::Unauthorized);
	}
	if claims.exp <= Utc::now().timestamp() {
		return Err(Error::Unauthorized);
	}
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: Uuid::nil(),
		tenant: claims.tenant.clone(),
		subject: claims.subject.clone(),
	};
	let scope = claims.into_scope();
	Ok((identity, scope))
}
