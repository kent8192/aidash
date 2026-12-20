//! Python json.dumps(sort_keys=True, separators=(',', ':')).
//! Work on the original JSON so additive fields and explicit nulls remain signed.
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt::Write;

pub fn canonical_json(value: &Value, ascii: bool) -> String {
	fn encode(value: &Value, out: &mut String) {
		match value {
			Value::Object(map) => {
				out.push('{');
				let mut keys: Vec<_> = map.keys().collect();
				keys.sort_unstable();
				for (i, key) in keys.into_iter().enumerate() {
					if i != 0 {
						out.push(',')
					}
					out.push_str(&serde_json::to_string(key).unwrap());
					out.push(':');
					encode(&map[key], out);
				}
				out.push('}');
			}
			Value::Array(items) => {
				out.push('[');
				for (i, item) in items.iter().enumerate() {
					if i != 0 {
						out.push(',')
					}
					encode(item, out)
				}
				out.push(']');
			}
			Value::Number(n) if n.is_f64() => {
				// Python uses scientific notation outside [1e-4, 1e16).
				let f = n.as_f64().unwrap();
				if f != 0. && !(1e-4..1e16).contains(&f.abs()) {
					let repr = format!("{f:e}");
					let (digits, exp) = repr.split_once('e').unwrap();
					write!(out, "{digits}e{:+03}", exp.parse::<i32>().unwrap()).unwrap();
				} else {
					write!(out, "{f:?}").unwrap()
				}
			}
			_ => out.push_str(&value.to_string()),
		}
	}
	let mut json = String::new();
	encode(value, &mut json);
	if !ascii {
		return json;
	}
	let mut escaped = String::with_capacity(json.len());
	for unit in json.encode_utf16() {
		if unit >= 127 {
			write!(escaped, "\\u{unit:04x}").unwrap()
		} else {
			escaped.push(unit as u8 as char)
		}
	}
	escaped
}

fn excluding(value: &Value, field: &str, ascii: bool) -> String {
	let mut named = value.clone();
	if let Some(map) = named.as_object_mut() {
		map.remove(field);
	}
	canonical_json(&named, ascii)
}

pub fn request_wire(request: &Value) -> String {
	excluding(request, "proxy_credential", true)
}
pub fn request_identity(request: &Value) -> String {
	hex::encode(Sha256::digest(request_wire(request)))
}
pub fn allocation_wire(receipt: &Value) -> String {
	excluding(receipt, "digest", false)
}
pub fn allocation_digest(receipt: &Value) -> String {
	hex::encode(Sha256::digest(allocation_wire(receipt)))
}
pub fn receipt_wire(result: &Value) -> String {
	excluding(result, "auth", true)
}
fn proof(result: &Value, key: &[u8]) -> Hmac<Sha256> {
	let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
	mac.update(receipt_wire(result).as_bytes());
	mac
}
pub fn sign_receipt(result: &Value, key: &[u8]) -> String {
	hex::encode(proof(result, key).finalize().into_bytes())
}
pub fn verify_receipt(result: &Value, key: &[u8]) -> bool {
	let Some(auth) = result.get("auth").and_then(Value::as_str) else {
		return false;
	};
	let mut bytes = [0; 32];
	!auth.bytes().any(|c| c.is_ascii_uppercase())
		&& hex::decode_to_slice(auth, &mut bytes).is_ok()
		&& proof(result, key).verify_slice(&bytes).is_ok()
}
