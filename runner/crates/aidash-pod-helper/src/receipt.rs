//! HMAC-SHA256 receipt signing built on `aidash-runner-protocol`'s canonical bytes (ADR 0236).
use aidash_runner_protocol::canonical::receipt_wire;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt::Write;

pub fn sign_receipt(result: &Value, key: &[u8]) -> String {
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
	inner.update(receipt_wire(result).as_bytes());
	let inner_hash = inner.finalize();
	let mut outer = Sha256::new();
	outer.update(opad);
	outer.update(inner_hash);
	let mut out = String::with_capacity(64);
	for byte in outer.finalize() {
		write!(out, "{byte:02x}").unwrap();
	}
	out
}
