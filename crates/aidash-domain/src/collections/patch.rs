//! Pure RFC 7396 JSON Merge Patch for collection records (#1655).
use crate::{Error, Result};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// Applies an RFC 7396 JSON Merge Patch to a JSON object record.
///
/// Both `target` and `patch` must be JSON objects. Nested objects are merged
/// recursively, keys mapped to `null` are removed, and arrays or scalars replace
/// the existing value. Returns the patched object and the sorted, deduplicated
/// list of top-level keys whose values were added, removed, or changed.
pub fn apply_merge_patch(target: &Value, patch: &Value) -> Result<(Value, Vec<String>)> {
	let Some(target_obj) = target.as_object() else {
		return Err(Error::Invalid("record data must be a JSON object".into()));
	};
	let Some(patch_obj) = patch.as_object() else {
		return Err(Error::Invalid("merge patch must be a JSON object".into()));
	};
	let mut changed = BTreeSet::new();
	let mut result = target_obj.clone();
	for (key, patch_val) in patch_obj {
		match patch_val {
			Value::Null => {
				if result.remove(key).is_some() {
					changed.insert(key.clone());
				}
			}
			Value::Object(patch_child) => match result.get(key) {
				Some(Value::Object(old_child)) => {
					let (merged, child_changed) = merge_object(old_child, patch_child);
					if child_changed {
						changed.insert(key.clone());
						result.insert(key.clone(), Value::Object(merged));
					}
				}
				_ => {
					let merged = build_object_without_nulls(patch_child);
					changed.insert(key.clone());
					result.insert(key.clone(), Value::Object(merged));
				}
			},
			other => {
				if result.get(key) != Some(other) {
					changed.insert(key.clone());
					result.insert(key.clone(), other.clone());
				}
			}
		}
	}
	Ok((Value::Object(result), changed.into_iter().collect()))
}

fn merge_object(
	target: &Map<String, Value>,
	patch: &Map<String, Value>,
) -> (Map<String, Value>, bool) {
	let mut result = target.clone();
	let mut changed = false;
	for (key, patch_val) in patch {
		match patch_val {
			Value::Null => {
				if result.remove(key).is_some() {
					changed = true;
				}
			}
			Value::Object(patch_child) => match result.get(key) {
				Some(Value::Object(old_child)) => {
					let (merged, child_changed) = merge_object(old_child, patch_child);
					if child_changed {
						changed = true;
						result.insert(key.clone(), Value::Object(merged));
					}
				}
				_ => {
					let merged = build_object_without_nulls(patch_child);
					changed = true;
					result.insert(key.clone(), Value::Object(merged));
				}
			},
			other => {
				if result.get(key) != Some(other) {
					changed = true;
					result.insert(key.clone(), other.clone());
				}
			}
		}
	}
	(result, changed)
}

fn build_object_without_nulls(patch: &Map<String, Value>) -> Map<String, Value> {
	let mut result = Map::new();
	for (key, val) in patch {
		match val {
			Value::Null => {}
			Value::Object(child) => {
				result.insert(
					key.clone(),
					Value::Object(build_object_without_nulls(child)),
				);
			}
			other => {
				result.insert(key.clone(), other.clone());
			}
		}
	}
	result
}
