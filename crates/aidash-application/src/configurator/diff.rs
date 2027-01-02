//! What one call changed about one item, field by field, for a person to read.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ConfiguratorChange")]
pub enum Change {
	Created,
	Updated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "ConfiguratorTargetKind")]
pub enum TargetKind {
	Model,
	Skill,
	Agent,
	Plugin,
	Script,
	Connection,
	Workspace,
	Invitation,
	Image,
	DependencyPolicy,
	DependencyException,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "ConfiguratorDiffField")]
pub struct DiffField {
	/// The way to it inside the item, such as `engine.model`.
	pub field: String,
	pub before: Option<String>,
	pub after: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConfiguratorDiff {
	pub tool_call_id: Option<Uuid>,
	pub change: Change,
	pub target_kind: TargetKind,
	pub target_id: Option<String>,
	pub label: String,
	/// Empty if the item was already as asked.
	pub fields: Vec<DiffField>,
}

impl ConfiguratorDiff {
	pub(super) fn of(
		target_kind: TargetKind,
		target_id: Option<String>,
		label: &str,
		before: Option<&Value>,
		after: &Value,
	) -> Self {
		let mut fields: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
		for (field, text) in before.map(flat).unwrap_or_default() {
			fields.entry(field).or_default().0 = Some(text);
		}
		for (field, text) in flat(after) {
			fields.entry(field).or_default().1 = Some(text);
		}
		Self {
			tool_call_id: None,
			change: if before.is_some() {
				Change::Updated
			} else {
				Change::Created
			},
			target_kind,
			target_id,
			label: label.into(),
			fields: fields
				.into_iter()
				.filter(|(field, (before, after))| field != "id" && before != after)
				.map(|(field, (before, after))| DiffField {
					field,
					before,
					after,
				})
				.collect(),
		}
	}
}

/// The fields of `item` that have a value.
fn flat(item: &Value) -> BTreeMap<String, String> {
	let mut fields = BTreeMap::new();
	flatten(String::new(), item, &mut fields);
	fields
}

fn flatten(path: String, value: &Value, fields: &mut BTreeMap<String, String>) {
	let text = match value {
		Value::Null => return,
		// A schema is one text: nobody reads it key by key.
		Value::Object(map) if !path.ends_with("_schema") => {
			for (key, value) in map {
				let path = if path.is_empty() {
					key.clone()
				} else {
					format!("{path}.{key}")
				};
				flatten(path, value, fields);
			}
			return;
		}
		Value::Array(items) if items.is_empty() => return,
		Value::Array(items)
			if items
				.iter()
				.all(|item| !item.is_object() && !item.is_array()) =>
		{
			items.iter().map(word).collect::<Vec<_>>().join("\n")
		}
		Value::Object(_) | Value::Array(_) => format!("{value:#}"),
		value => word(value),
	};
	fields.insert(path, text);
}

fn word(value: &Value) -> String {
	value
		.as_str()
		.map_or_else(|| value.to_string(), str::to_owned)
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn a_change_shows_the_fields_that_differ_and_no_others() {
		let before = json!({
			"id": "1", "name": "Reader", "engine": {"kind": "internal_model", "model": null},
			"skill_ids": ["a"], "input_schema": {"type": "object"}, "enabled": true,
		});
		let after = json!({
			"id": "2", "name": "Reader", "engine": {"kind": "external_acp", "model": "large"},
			"skill_ids": ["a", "b"], "input_schema": {"type": "array"}, "enabled": true,
		});
		let of = |before, after| {
			ConfiguratorDiff::of(TargetKind::Agent, Some("2".into()), "Reader", before, after)
		};
		let shown = |diff: &ConfiguratorDiff| {
			diff.fields
				.iter()
				.map(|f| (f.field.clone(), f.before.clone(), f.after.clone()))
				.collect::<Vec<_>>()
		};
		let field = |name: &str, before: Option<&str>, after: Option<&str>| {
			let owned = |text: Option<&str>| text.map(str::to_owned);
			(name.to_owned(), owned(before), owned(after))
		};

		let changed = of(Some(&before), &after);
		assert_eq!(changed.change, Change::Updated);
		assert_eq!(
			shown(&changed),
			[
				field("engine.kind", Some("internal_model"), Some("external_acp")),
				field("engine.model", None, Some("large")),
				field(
					"input_schema",
					Some("{\n  \"type\": \"object\"\n}"),
					Some("{\n  \"type\": \"array\"\n}"),
				),
				field("skill_ids", Some("a"), Some("a\nb")),
			]
		);
		let made = of(None, &before);
		assert_eq!(made.change, Change::Created);
		assert!(made.fields.iter().all(|field| field.before.is_none()));
		assert!(of(Some(&after), &after).fields.is_empty());
	}
}
