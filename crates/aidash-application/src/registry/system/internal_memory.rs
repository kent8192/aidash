//! Release-owned JSON contracts for the document Memory providers (ADR 0241).
use aidash_domain::{
	registry::{Entry, bindings::QualifiedRef},
	tool::{preinstalled::MemoryGroup, providers::core_descriptor},
};
use serde_json::json;

pub(super) fn entries(node: &str) -> crate::Result<Vec<Entry>> {
	MemoryGroup::ALL
		.into_iter()
		.flat_map(MemoryGroup::operations)
		.map(|operation| entry(node, operation))
		.collect()
}

pub(crate) fn declaration(operation: &str) -> crate::Result<(&'static str, serde_json::Value)> {
	let (description, required, mut fields) = match operation {
		"memory_list" => (
			"List authorized Memory documents by path prefix.",
			vec!["scope"],
			json!({
				"path_prefix":{"type":"string"}, "cursor":{"type":"string"}
			}),
		),
		"memory_grep" => (
			"Search authorized Memory documents by keyword or bounded regular expression.",
			vec!["scope", "query"],
			json!({
				"query":{"type":"string"}, "regex":{"type":"boolean"}, "case_sensitive":{"type":"boolean"},
				"category":{"type":"string"}, "path_prefix":{"type":"string"}, "after":{"type":"string"},
				"before":{"type":"string"}, "limit":{"type":"integer","minimum":1}, "cursor":{"type":"string"}
			}),
		),
		"memory_read" => (
			"Read an authorized range of a Memory document.",
			vec!["scope", "path"],
			json!({
				"path":{"type":"string","minLength":1}, "from_line":{"type":"integer","minimum":1},
				"through_line":{"type":"integer","minimum":1}, "char_offset":{"type":"integer","minimum":0},
				"revision":{"type":"integer","minimum":0}
			}),
		),
		"memory_amend" => (
			"Incrementally amend a topic Memory document (not INDEX.md, which is host-managed). Use create at revision 0 or append_amendment with content and optional one-line summary. Use a stable section_id for replace_section, mark_superseded or propose_verification. Propose promote or modify with applicability and optional replacement content, or clear without content. Only a person can confirm. Re-read and re-evaluate on conflict.",
			vec![
				"scope",
				"path",
				"operation",
				"expected_revision",
				"idempotency_key",
				"reason",
			],
			json!({
				"path":{"type":"string","minLength":1},
				"operation":{"type":"string","enum":["create","append_amendment","replace_section","mark_superseded","propose_verification"]},
				"expected_revision":{"type":"integer","minimum":0}, "idempotency_key":{"type":"string","minLength":1},
				"reason":{"type":"string","minLength":1},
				"section_id":{"type":"string","pattern":"^[a-zA-Z0-9_-]+$"},
				"content":{"type":"string","minLength":1},
				"summary":{"type":"string","minLength":1},
				"proposal":{"type":"string","enum":["promote","modify","clear"]},
				"applicability":{"type":"string","minLength":1}
			}),
		),
		_ => {
			return Err(crate::Error::Invalid(format!(
				"missing Memory declaration for {operation}"
			)));
		}
	};
	fields["scope"] = json!({"type":"string","enum":["tenant","node","personal"]});
	fields["node"] = json!({"type":"string"});
	Ok((
		description,
		json!({"type":"object","required":required,"properties":fields,"additionalProperties":false}),
	))
}

fn entry(node: &str, operation: &str) -> crate::Result<Entry> {
	let (description, schema) = declaration(operation)?;
	let target = QualifiedRef::builtin(node, operation);
	Ok(Entry {
		id: target.id,
		version: target.version,
		kind: "tool".into(),
		name: [("en".into(), operation.into())].into(),
		description: [("en".into(), description.into())].into(),
		tags: vec!["preinstalled".into()],
		languages: vec![],
		capabilities: vec![operation.into()],
		schema,
		config: serde_json::to_value(core_descriptor(node, operation)?)?,
		installation: None,
		binding_normalization: None,
	})
}
