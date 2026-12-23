//! Digests and HMAC proofs over the canonical wire bytes `aidash-runner-protocol`
//! defines (ADR 0236). The server, the Runner and the Pod helper share these, so
//! the side that signs and the side that verifies cannot drift apart.
use aidash_runner_protocol::canonical::{allocation_wire, receipt_wire, request_wire};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// SHA-256 of the request wire without `proxy_credential` (#1730).
pub fn request_identity(request: &Value) -> String {
	format!("{:x}", Sha256::digest(request_wire(request)))
}

/// SHA-256 of the allocation receipt wire without its own `digest`.
pub fn allocation_digest(receipt: &Value) -> String {
	format!("{:x}", Sha256::digest(allocation_wire(receipt)))
}

fn receipt_proof(result: &Value, key: &[u8]) -> Hmac<Sha256> {
	let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
	mac.update(receipt_wire(result).as_bytes());
	mac
}

/// The lowercase hex HMAC-SHA256 proof of a helper receipt.
pub fn sign_receipt(result: &Value, key: &[u8]) -> String {
	format!("{:x}", receipt_proof(result, key).finalize().into_bytes())
}

/// Accept only a lowercase hex proof that matches the receipt's other fields.
pub fn verify_receipt(result: &Value, key: &[u8]) -> bool {
	let Some(auth) = result.get("auth").and_then(Value::as_str) else {
		return false;
	};
	if auth.len() != 64 || !auth.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
		return false;
	}
	let bytes: Vec<u8> = (0..32)
		.map(|i| u8::from_str_radix(&auth[2 * i..2 * i + 2], 16).expect("checked hex"))
		.collect();
	receipt_proof(result, key).verify_slice(&bytes).is_ok()
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	/// The digests and proofs the Python Runner computes (#1730).
	fn vectors() -> Value {
		serde_json::from_str(include_str!(concat!(
			env!("CARGO_MANIFEST_DIR"),
			"/../../runner/fixtures/wire-parity-golden.json"
		)))
		.unwrap()
	}

	#[test]
	fn digests_match_the_python_runner() {
		let vectors = vectors();
		let identities = vectors["identities"].as_array().unwrap();
		assert!(!identities.is_empty());
		for case in identities {
			assert_eq!(request_identity(&case["request"]), case["sha256"]);
		}
		let allocation = &vectors["allocation"];
		assert_eq!(
			allocation_digest(&allocation["receipt"]),
			allocation["sha256"]
		);
	}

	#[test]
	fn proofs_match_the_python_runner_and_reject_changes() {
		let vectors = vectors();
		let proofs = vectors["proofs"].as_array().unwrap();
		assert!(!proofs.is_empty());
		for case in proofs {
			let key = case["key"].as_str().unwrap().as_bytes();
			let mut result = case["result"].clone();
			assert_eq!(sign_receipt(&result, key), case["auth"]);
			assert!(!verify_receipt(&result, key));
			result["auth"] = case["auth"].clone();
			assert!(verify_receipt(&result, key));
			assert!(!verify_receipt(&result, b"another key"));
			result["exit_code"] = json!(0);
			assert!(!verify_receipt(&result, key));
		}
	}

	#[test]
	fn only_64_lowercase_hex_characters_are_a_proof() {
		let vectors = vectors();
		let case = &vectors["proofs"][0];
		let key = case["key"].as_str().unwrap().as_bytes();
		let auth = case["auth"].as_str().unwrap();
		let mut result = case["result"].clone();
		for invalid in [
			json!(auth.to_ascii_uppercase()),
			json!(auth[..62]),
			json!(format!("{auth}00")),
			json!(format!("+{}", &auth[1..])),
			json!("é".repeat(32)),
			json!(""),
			json!(1),
			Value::Null,
		] {
			result["auth"] = invalid.clone();
			assert!(!verify_receipt(&result, key), "{invalid}");
		}
	}
}
