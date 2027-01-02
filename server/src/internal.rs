//! Shared signed service-to-service proof and HTTP client helper between the standalone
//! Egress gateway and the Aidash server (ADR 0291, ADR 0295 Slice S5).
use crate::Store;
use aidash_application as app;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use http::header::CONTENT_TYPE;
use serde::{Serialize, de::DeserializeOwned};
use sha2::Sha256;
use zeroize::Zeroizing;

/// HTTP header carrying the HMAC-SHA256 proof over timestamp, path, and request body.
pub(crate) const PROOF: &str = "x-aidash-gateway-proof";

/// Allowed clock skew (plus delivery delay) between gateway and server.
const PROOF_SECONDS: i64 = 60;

fn service_key(store: &Store) -> app::Result<Zeroizing<[u8; 32]>> {
	let mut key = Zeroizing::new([0_u8; 32]);
	Hkdf::<Sha256>::new(None, store.identity.signing_key()?)
		.expand(b"external-agent-gateway-service/v1", key.as_mut())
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

/// Sign `path` and every byte of `body` with the shared gateway service key.
pub(crate) fn service_proof(store: &Store, path: &str, body: &[u8]) -> app::Result<String> {
	let at = Utc::now().timestamp();
	let key = service_key(store)?;
	let tag = mac(&key, &[&at.to_be_bytes(), path.as_bytes(), b"\0", body]).finalize();
	Ok(format!("{at}.{}", URL_SAFE_NO_PAD.encode(tag.into_bytes())))
}

/// Verify a gateway service proof against `path`, `body`, and current clock skew.
pub(crate) fn verify_service(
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
	let key = service_key(store)?;
	mac(&key, &[&at.to_be_bytes(), path.as_bytes(), b"\0", body])
		.verify_slice(&tag)
		.map_err(|_| refused())
}

/// Post a signed JSON payload from the standalone gateway to an internal server route.
pub(crate) async fn post_signed<Req: Serialize, Resp: DeserializeOwned>(
	store: &Store,
	client: &reqwest::Client,
	server: &str,
	path: &str,
	request: &Req,
) -> app::Result<Resp> {
	let body = serde_json::to_vec(request)?;
	let proof = service_proof(store, path, &body)?;
	let failed = |error: reqwest::Error| app::Error::Port(Box::new(error));
	let response = client
		.post(format!("{}{path}", server.trim_end_matches('/')))
		.header(PROOF, proof)
		.header(CONTENT_TYPE, "application/json")
		.body(body)
		.send()
		.await
		.map_err(failed)?
		.error_for_status()
		.map_err(failed)?;
	let bytes = response.bytes().await.map_err(failed)?;
	Ok(serde_json::from_slice(&bytes)?)
}
