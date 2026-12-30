//! The proofs that travel between Aidash, the Pod of a job and the Egress gateway. Each kind has a
//! key of its own, so that none passes for another (ADR 0291).
use super::*;
use aidash_capability::acp::{self as run_tokens, AcpOperationClaims, MAX_LIFETIME_SECS};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use secrecy::SecretString;
use sha2::Sha256;
use zeroize::Zeroizing;

const SIGN_IN: &str = "acp-auth.v1.";
const MAX_TOKEN_LEN: usize = 4096;
/// How far apart the clocks of the gateway and the server may be, delays included.
const PROOF_SECONDS: i64 = 60;

#[derive(Clone, Copy)]
pub(super) enum Purpose {
	/// Calls the control routes of a Run's turn.
	Control,
	/// Uses the model gateway. The Agent can read it, so it opens no control route.
	Gateway,
	/// Calls the control routes of a sign-in.
	SignIn,
	/// Proves that the gateway itself asks the server.
	Service,
}

fn key(store: &Store, purpose: Purpose) -> app::Result<Zeroizing<[u8; 32]>> {
	let info: &[u8] = match purpose {
		Purpose::Control => b"external-agent-control/v1",
		Purpose::Gateway => b"external-agent-gateway/v1",
		Purpose::SignIn => b"external-agent-sign-in/v1",
		Purpose::Service => b"external-agent-gateway-service/v1",
	};
	let mut key = Zeroizing::new([0_u8; 32]);
	Hkdf::<Sha256>::new(None, store.identity.signing_key()?)
		.expand(info, key.as_mut())
		.expect("fixed HKDF output");
	Ok(key)
}

fn mac(key: &[u8; 32], parts: &[&[u8]]) -> Hmac<Sha256> {
	let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts every key length");
	for part in parts {
		mac.update(part);
	}
	mac
}

/// A token for one turn of a Run.
pub(super) fn of_run(
	store: &Store,
	purpose: Purpose,
	tenant: TenantId,
	auth: RunAuthority,
	operation: OperationId,
) -> app::Result<SecretString> {
	let now = u64::try_from(Utc::now().timestamp()).unwrap_or_default();
	let claims = AcpOperationClaims {
		tenant_id: tenant,
		workspace_id: auth.workspace_id,
		task_id: auth.task_id,
		run_id: auth.run_id,
		execution_generation: auth.generation,
		operation_id: operation,
		iat: now,
		exp: now + MAX_LIFETIME_SECS,
	};
	run_tokens::mint(&claims, &*key(store, purpose)?)
		.map_err(|failure| app::Error::Internal(format!("External Agent token: {failure:?}")))
}

pub(super) fn verify_run(
	store: &Store,
	purpose: Purpose,
	token: &str,
	operation: OperationId,
) -> app::Result<AcpOperationClaims> {
	let now = u64::try_from(Utc::now().timestamp()).unwrap_or_default();
	run_tokens::verify(token, &*key(store, purpose)?, operation, now)
		.map_err(|_| app::Error::Unauthorized)
}

/// What the Pod of a sign-in may do, which has no Run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SignInClaims {
	pub tenant_id: TenantId,
	pub profile_id: Uuid,
	pub harness: Harness,
	/// The login that this sign-in replaces.
	pub credential_generation: i64,
	pub operation_id: OperationId,
	pub exp: i64,
}

pub(super) fn of_sign_in(store: &Store, claims: &SignInClaims) -> app::Result<SecretString> {
	let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims)?);
	let key = key(store, Purpose::SignIn)?;
	let tag = mac(&key, &[SIGN_IN.as_bytes(), payload.as_bytes()]).finalize();
	let tag = URL_SAFE_NO_PAD.encode(tag.into_bytes());
	Ok(format!("{SIGN_IN}{payload}.{tag}").into())
}

pub(super) fn verify_sign_in(
	store: &Store,
	token: &str,
	operation: OperationId,
) -> app::Result<SignInClaims> {
	let refused = || app::Error::Unauthorized;
	let (payload, tag) = token
		.strip_prefix(SIGN_IN)
		.filter(|rest| rest.len() <= MAX_TOKEN_LEN)
		.and_then(|rest| rest.split_once('.'))
		.ok_or_else(refused)?;
	let decode = |text: &str| URL_SAFE_NO_PAD.decode(text).map_err(|_| refused());
	let key = key(store, Purpose::SignIn)?;
	mac(&key, &[SIGN_IN.as_bytes(), payload.as_bytes()])
		.verify_slice(&decode(tag)?)
		.map_err(|_| refused())?;
	let claims: SignInClaims = serde_json::from_slice(&decode(payload)?).map_err(|_| refused())?;
	if claims.operation_id != operation || claims.exp <= Utc::now().timestamp() {
		return Err(refused());
	}
	Ok(claims)
}

/// A proof that covers the route and every byte of `body`.
pub(super) fn service_proof(store: &Store, path: &str, body: &[u8]) -> app::Result<String> {
	let at = Utc::now().timestamp();
	let key = key(store, Purpose::Service)?;
	let tag = mac(&key, &[&at.to_be_bytes(), path.as_bytes(), b"\0", body]).finalize();
	Ok(format!("{at}.{}", URL_SAFE_NO_PAD.encode(tag.into_bytes())))
}

pub(super) fn verify_service(
	store: &Store,
	proof: &str,
	path: &str,
	body: &[u8],
) -> app::Result<()> {
	let refused = || app::Error::Unauthorized;
	let (at, tag) = proof.split_once('.').ok_or_else(refused)?;
	let at: i64 = at.parse().map_err(|_| refused())?;
	if at.abs_diff(Utc::now().timestamp()) > PROOF_SECONDS.unsigned_abs() {
		return Err(refused());
	}
	let tag = URL_SAFE_NO_PAD.decode(tag).map_err(|_| refused())?;
	let key = key(store, Purpose::Service)?;
	mac(&key, &[&at.to_be_bytes(), path.as_bytes(), b"\0", body])
		.verify_slice(&tag)
		.map_err(|_| refused())
}
