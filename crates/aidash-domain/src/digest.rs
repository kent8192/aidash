//! Streaming SHA-256 and byte-counting writers for canonical JSON digests.
//!
//! Avoids materializing full `serde_json::Value` DOMs when computing request
//! identities (`cache_identity`, `inference_digest`, `source_request_digest`,
//! and `model_call` digests) while preserving exact sorted-key JSON output
//! matching `serde_json::to_value(...).to_string()`.
use crate::{Error, Result};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::io::{self, Write};

/// `std::io::Write` adapter that feeds bytes directly into a `Sha256` hasher.
pub struct Sha256Writer {
	hasher: Sha256,
}

impl Default for Sha256Writer {
	fn default() -> Self {
		Self::new()
	}
}

impl Sha256Writer {
	pub fn new() -> Self {
		Self {
			hasher: Sha256::new(),
		}
	}

	pub fn finish_hex(self) -> String {
		format!("{:x}", self.hasher.finalize())
	}

	pub fn finish_prefixed(self) -> String {
		format!("sha256:{:x}", self.hasher.finalize())
	}
}

impl Write for Sha256Writer {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.hasher.update(buf);
		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

/// `std::io::Write` adapter that counts exact serialized UTF-8 bytes without allocating.
#[derive(Default)]
pub struct CountWriter {
	count: usize,
}

impl CountWriter {
	pub fn new() -> Self {
		Self { count: 0 }
	}

	pub fn count(&self) -> usize {
		self.count
	}
}

impl Write for CountWriter {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		self.count = self.count.saturating_add(buf.len());
		Ok(buf.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

/// Streams a JSON object whose fields are written in exact lexicographical order.
pub struct CanonicalObject<'a, W: Write> {
	writer: &'a mut W,
	first: bool,
	#[cfg(debug_assertions)]
	last_key: Option<&'static str>,
}

impl<'a, W: Write> CanonicalObject<'a, W> {
	pub fn begin(writer: &'a mut W) -> Result<Self> {
		writer
			.write_all(b"{")
			.map_err(|e| Error::Invalid(e.to_string()))?;
		Ok(Self {
			writer,
			first: true,
			#[cfg(debug_assertions)]
			last_key: None,
		})
	}

	pub fn field_with(
		&mut self,
		key: &'static str,
		write_val: impl FnOnce(&mut W) -> Result<()>,
	) -> Result<()> {
		#[cfg(debug_assertions)]
		{
			if let Some(prev) = self.last_key {
				debug_assert!(
					prev < key,
					"canonical JSON object keys out of order: {prev:?} >= {key:?}"
				);
			}
			self.last_key = Some(key);
		}
		if !self.first {
			self.writer
				.write_all(b",")
				.map_err(|e| Error::Invalid(e.to_string()))?;
		}
		self.first = false;
		write_json_str(self.writer, key)?;
		self.writer
			.write_all(b":")
			.map_err(|e| Error::Invalid(e.to_string()))?;
		write_val(self.writer)
	}

	pub fn field_json<T: Serialize + ?Sized>(
		&mut self,
		key: &'static str,
		value: &T,
	) -> Result<()> {
		self.field_with(key, |w| write_canonical_serialize(w, value))
	}

	pub fn field_str(&mut self, key: &'static str, value: &str) -> Result<()> {
		self.field_with(key, |w| write_json_str(w, value))
	}

	pub fn field_bool(&mut self, key: &'static str, value: bool) -> Result<()> {
		self.field_with(key, |w| {
			w.write_all(if value { b"true" } else { b"false" })
				.map_err(|e| Error::Invalid(e.to_string()))
		})
	}

	pub fn field_u64(&mut self, key: &'static str, value: u64) -> Result<()> {
		self.field_with(key, |w| {
			serde_json::to_writer(&mut *w, &value).map_err(|e| Error::Invalid(e.to_string()))
		})
	}

	pub fn finish(self) -> Result<()> {
		self.writer
			.write_all(b"}")
			.map_err(|e| Error::Invalid(e.to_string()))
	}
}

/// Write a single JSON string using `serde_json` escaping rules.
pub fn write_json_str(writer: &mut impl Write, value: &str) -> Result<()> {
	serde_json::to_writer(writer, value).map_err(|e| Error::Invalid(e.to_string()))
}

/// Write a `serde_json::Value` with all nested object keys sorted lexicographically.
pub fn write_canonical_value(writer: &mut impl Write, value: &Value) -> Result<()> {
	match value {
		Value::Null => writer
			.write_all(b"null")
			.map_err(|e| Error::Invalid(e.to_string())),
		Value::Bool(b) => writer
			.write_all(if *b { b"true" } else { b"false" })
			.map_err(|e| Error::Invalid(e.to_string())),
		Value::Number(n) => {
			serde_json::to_writer(writer, n).map_err(|e| Error::Invalid(e.to_string()))
		}
		Value::String(s) => write_json_str(writer, s),
		Value::Array(items) => {
			writer
				.write_all(b"[")
				.map_err(|e| Error::Invalid(e.to_string()))?;
			for (i, item) in items.iter().enumerate() {
				if i > 0 {
					writer
						.write_all(b",")
						.map_err(|e| Error::Invalid(e.to_string()))?;
				}
				write_canonical_value(writer, item)?;
			}
			writer
				.write_all(b"]")
				.map_err(|e| Error::Invalid(e.to_string()))
		}
		Value::Object(map) => {
			writer
				.write_all(b"{")
				.map_err(|e| Error::Invalid(e.to_string()))?;
			// With default serde_json features Map is BTreeMap (already sorted).
			// Sorting refs protects against preserve_order being enabled later.
			let mut entries: Vec<(&String, &Value)> = map.iter().collect();
			entries.sort_by(|(a, _), (b, _)| a.cmp(b));
			for (i, (k, v)) in entries.into_iter().enumerate() {
				if i > 0 {
					writer
						.write_all(b",")
						.map_err(|e| Error::Invalid(e.to_string()))?;
				}
				write_json_str(writer, k)?;
				writer
					.write_all(b":")
					.map_err(|e| Error::Invalid(e.to_string()))?;
				write_canonical_value(writer, v)?;
			}
			writer
				.write_all(b"}")
				.map_err(|e| Error::Invalid(e.to_string()))
		}
	}
}

/// Convert a single small element (e.g., one `ToolSpec` or one `NativeMessage`)
/// to canonical sorted-key JSON without materializing the outer collection DOM.
pub fn write_canonical_serialize<T: Serialize + ?Sized>(
	writer: &mut impl Write,
	value: &T,
) -> Result<()> {
	let val = serde_json::to_value(value).map_err(|e| Error::Invalid(e.to_string()))?;
	write_canonical_value(writer, &val)
}

/// Stream a slice element-by-element in canonical JSON without allocating a DOM for the slice.
pub fn write_canonical_slice<T: Serialize>(writer: &mut impl Write, items: &[T]) -> Result<()> {
	writer
		.write_all(b"[")
		.map_err(|e| Error::Invalid(e.to_string()))?;
	for (i, item) in items.iter().enumerate() {
		if i > 0 {
			writer
				.write_all(b",")
				.map_err(|e| Error::Invalid(e.to_string()))?;
		}
		write_canonical_serialize(writer, item)?;
	}
	writer
		.write_all(b"]")
		.map_err(|e| Error::Invalid(e.to_string()))
}

/// Compute `sha256:<hex>` of a single string serialized as a JSON string literal.
pub fn json_str_digest(value: &str) -> String {
	let mut writer = Sha256Writer::new();
	let _ = write_json_str(&mut writer, value);
	writer.finish_prefixed()
}

/// Compute lowercase hex SHA-256 of raw bytes.
pub fn raw_hex_sha256(bytes: &[u8]) -> String {
	format!("{:x}", Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn canonical_object_matches_serde_json_value_digest() {
		let mut writer = Sha256Writer::new();
		let mut obj = CanonicalObject::begin(&mut writer).unwrap();
		obj.field_u64("a", 1).unwrap();
		obj.field_str("b", "東京\n\"quote\"").unwrap();
		obj.field_json("c", &json!({"z": 1, "a": [true, null]}))
			.unwrap();
		obj.finish().unwrap();
		let expected = crate::registry::rules::digest(
			&json!({"c": {"a": [true, null], "z": 1}, "b": "東京\n\"quote\"", "a": 1}),
		);
		assert_eq!(writer.finish_prefixed(), expected);
	}

	#[test]
	fn json_str_digest_matches_value_digest() {
		let sample = "retry/key:\"東京\"\n";
		assert_eq!(
			json_str_digest(sample),
			crate::registry::rules::digest(&json!(sample))
		);
	}
}
