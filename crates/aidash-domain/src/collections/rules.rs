//! Record path extraction, size checks, rule validation, and unique-key
//! canonicalization (#1655).
use super::{
	MAX_VALUE_BYTES,
	types::{CollectionRule, CollectionRuleKind, FieldPath, FieldValueType, RuleViolation},
};
use crate::{Error, Result};
use chrono::DateTime;
use serde_json::Value;
use std::fmt::Write as _;
use uuid::Uuid;

/// Largest integer magnitude exactly representable as an IEEE-754 `f64` (2^53).
const MAX_EXACT_F64_INT: f64 = 9_007_199_254_740_992.0;

/// Walks `doc` along `path`'s segments through JSON objects.
pub fn extract_path<'a>(doc: &'a Value, path: &FieldPath) -> Option<&'a Value> {
	let mut current = doc;
	for segment in path.segments() {
		current = current.as_object()?.get(segment)?;
	}
	Some(current)
}

/// Returns `true` for both missing fields (`None`) and JSON `null` values.
pub fn is_empty_value(val: Option<&Value>) -> bool {
	matches!(val, None | Some(Value::Null))
}

/// Verifies that the serialized JSON representation of `data` fits within
/// [`MAX_VALUE_BYTES`].
pub fn validate_record_size(data: &Value) -> Result<()> {
	let bytes = serde_json::to_vec(data)?.len();
	if bytes > MAX_VALUE_BYTES {
		return Err(Error::Invalid(format!(
			"record data exceeds maximum size of {MAX_VALUE_BYTES} bytes"
		)));
	}
	Ok(())
}

/// Returns whether `val` satisfies the declared [`FieldValueType`].
pub(crate) fn value_matches_type(val: &Value, expected: FieldValueType) -> bool {
	match expected {
		FieldValueType::Text => val.is_string(),
		FieldValueType::Number => val.as_f64().is_some_and(f64::is_finite),
		FieldValueType::Integer => val.is_i64(),
		FieldValueType::Boolean => val.is_boolean(),
		FieldValueType::Datetime => val
			.as_str()
			.is_some_and(|s| DateTime::parse_from_rfc3339(s).is_ok()),
	}
}

/// Validates a JSON record against all non-uniqueness rules.
///
/// `Unique` rules and live same-Node existence for `Reference` rules are
/// enforced by the repository inside a transaction.
pub fn validate_record(data: &Value, rules: &[CollectionRule]) -> Vec<RuleViolation> {
	let mut violations = Vec::new();
	for rule in rules {
		let val = extract_path(data, &rule.field_path);
		match &rule.kind {
			CollectionRuleKind::Unique => {}
			CollectionRuleKind::Required => {
				if is_empty_value(val) {
					violations.push(RuleViolation {
						rule_id: rule.id,
						field_path: rule.field_path.as_str().to_owned(),
						rule_kind: rule.kind.as_str().to_owned(),
						message: format!("field '{}' is required", rule.field_path),
					});
				}
			}
			CollectionRuleKind::Type(expected) => {
				if !is_empty_value(val)
					&& let Some(actual) = val
					&& !value_matches_type(actual, *expected)
				{
					violations.push(RuleViolation {
						rule_id: rule.id,
						field_path: rule.field_path.as_str().to_owned(),
						rule_kind: rule.kind.as_str().to_owned(),
						message: format!(
							"field '{}' must have type '{}'",
							rule.field_path, expected
						),
					});
				}
			}
			CollectionRuleKind::Reference { .. } => {
				if !is_empty_value(val)
					&& let Some(actual) = val
					&& !actual.as_str().is_some_and(|s| Uuid::parse_str(s).is_ok())
				{
					violations.push(RuleViolation {
						rule_id: rule.id,
						field_path: rule.field_path.as_str().to_owned(),
						rule_kind: rule.kind.as_str().to_owned(),
						message: format!(
							"field '{}' must be a UUID referencing a live record",
							rule.field_path
						),
					});
				}
			}
		}
	}
	violations
}

/// Canonicalizes a JSON value for uniqueness indexing.
///
/// Returns `None` for top-level `null` (null values do not conflict) or any
/// non-finite number. Every JSON type carries a distinct tag prefix so values
/// of different types never collide, `1` and `1.0` canonicalize identically,
/// `-0.0` normalizes to `0`, and object keys are sorted.
pub fn normalize_unique_key(val: &Value) -> Option<String> {
	if val.is_null() {
		return None;
	}
	let mut out = String::new();
	encode_unique_key(val, &mut out)?;
	Some(out)
}

fn encode_unique_key(val: &Value, out: &mut String) -> Option<()> {
	match val {
		Value::Null => out.push('z'),
		Value::Bool(b) => out.push_str(if *b { "b:true" } else { "b:false" }),
		Value::Number(n) => {
			if let Some(i) = n.as_i64() {
				let _ = write!(out, "n:{i}");
			} else if let Some(u) = n.as_u64() {
				let _ = write!(out, "n:{u}");
			} else {
				let f = n.as_f64()?;
				if !f.is_finite() {
					return None;
				}
				if f == 0.0 {
					out.push_str("n:0");
				} else if f.fract() == 0.0 && (-MAX_EXACT_F64_INT..=MAX_EXACT_F64_INT).contains(&f)
				{
					let _ = write!(out, "n:{}", f as i64);
				} else {
					let _ = write!(out, "n:{f}");
				}
			}
		}
		Value::String(s) => {
			out.push_str("s:");
			out.push_str(&serde_json::to_string(s).ok()?);
		}
		Value::Array(items) => {
			out.push_str("a:[");
			for (i, item) in items.iter().enumerate() {
				if i > 0 {
					out.push(',');
				}
				encode_unique_key(item, out)?;
			}
			out.push(']');
		}
		Value::Object(map) => {
			let mut entries: Vec<(&str, &Value)> =
				map.iter().map(|(k, v)| (k.as_str(), v)).collect();
			entries.sort_unstable_by_key(|(k, _)| *k);
			out.push_str("o:{");
			for (i, (key, child)) in entries.into_iter().enumerate() {
				if i > 0 {
					out.push(',');
				}
				out.push_str(&serde_json::to_string(key).ok()?);
				out.push(':');
				encode_unique_key(child, out)?;
			}
			out.push('}');
		}
	}
	Some(())
}
