//! Canonical digest and HMAC-SHA256 receipt helpers built on `aidash-runner-protocol`.
use aidash_runner_protocol::canonical::{allocation_wire, receipt_wire, request_wire};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub fn request_identity(request: &Value) -> String {
	hex::encode(Sha256::digest(request_wire(request)))
}

pub fn allocation_digest(receipt: &Value) -> String {
	hex::encode(Sha256::digest(allocation_wire(receipt)))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
	let mut block = [0u8; 64];
	if key.len() > 64 {
		let hashed = Sha256::digest(key);
		block[..32].copy_from_slice(&hashed);
	} else {
		block[..key.len()].copy_from_slice(key);
	}
	let mut ipad = [0x36u8; 64];
	let mut opad = [0x5cu8; 64];
	for i in 0..64 {
		ipad[i] ^= block[i];
		opad[i] ^= block[i];
	}
	let mut inner = Sha256::new();
	inner.update(ipad);
	inner.update(data);
	let inner_hash = inner.finalize();
	let mut outer = Sha256::new();
	outer.update(opad);
	outer.update(inner_hash);
	outer.finalize().into()
}

pub fn sign_receipt(result: &Value, key: &[u8]) -> String {
	hex::encode(hmac_sha256(key, receipt_wire(result).as_bytes()))
}

pub fn verify_receipt(result: &Value, key: &[u8]) -> bool {
	let Some(auth) = result.get("auth").and_then(Value::as_str) else {
		return false;
	};
	let mut bytes = [0u8; 32];
	!auth.bytes().any(|c| c.is_ascii_uppercase())
		&& hex::decode_to_slice(auth, &mut bytes).is_ok()
		&& bool::from(hmac_sha256(key, receipt_wire(result).as_bytes()).ct_eq(&bytes))
}
