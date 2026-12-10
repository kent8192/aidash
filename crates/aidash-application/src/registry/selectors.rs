//! Replace selectors only in fields that carry Registry references.
use super::DefinitionLookup;
use crate::{Error, Result};
use aidash_domain::registry::{EntityRef, Entry};
use serde_json::Value;

pub(super) fn has_selectors(entry: &mut Entry) -> bool {
	references(entry)
		.into_iter()
		.any(|(field, _)| implicit(field))
}

pub(super) async fn pin(
	scope: &mut dyn DefinitionLookup,
	entry: &mut Entry,
	node: &str,
) -> Result<()> {
	for (field, kind) in references(entry) {
		if !implicit(field) {
			continue;
		}
		let reference: EntityRef = serde_json::from_value(field.clone())?;
		if field["registry_deployment"]
			.as_str()
			.is_some_and(|origin| origin != node)
		{
			return Err(Error::Invalid(format!(
				"{}@latest requires a definition in this Tenant's Registry",
				reference.id
			)));
		}
		field["version"] = Value::String(scope.latest_version(&reference, kind).await?);
	}
	Ok(())
}

fn implicit(field: &Value) -> bool {
	field.is_object()
		&& field
			.get("version")
			.is_none_or(|version| version == aidash_domain::registry::LATEST)
}

fn references(entry: &mut Entry) -> Vec<(&mut Value, &'static str)> {
	let mut refs = Vec::new();
	let Some(config) = entry.config.as_object_mut() else {
		return refs;
	};
	for (key, value) in config {
		let kind = match (entry.kind.as_str(), key.as_str()) {
			("agent" | "reranker", "model") => "model",
			("agent", "reference_embedding") => "embedding",
			("agent", "bindings") => {
				for binding in value.as_array_mut().into_iter().flatten() {
					let kind = match binding["kind"].as_str() {
						Some("tool") => "tool",
						Some("bundle") => "bundle",
						Some("skill") => "skill",
						Some("memory") => "memory",
						Some("source") => "source",
						Some("decider") => "decider",
						_ => continue,
					};
					if let Some(target) = binding.get_mut("target") {
						refs.push((target, kind));
					}
				}
				continue;
			}
			("bundle", "members") => {
				refs.extend(
					value
						.as_array_mut()
						.into_iter()
						.flatten()
						.map(|r| (r, "tool_or_bundle")),
				);
				continue;
			}
			("source", "memory") => "memory",
			("memory", "policy") => {
				for (role, reference) in value.as_object_mut().into_iter().flatten() {
					let kind = match role.as_str() {
						"extraction" | "derivation" | "reflection" => "model",
						"embedding" => "embedding",
						"reranker" => "reranker",
						"tokenizer" => "tokenizer",
						_ => continue,
					};
					refs.push((reference, kind));
				}
				continue;
			}
			("memory" | "source", "context_source") => {
				if let Some(tools) = value.get_mut("tools") {
					for (role, tool) in tools.as_object_mut().into_iter().flatten() {
						match role.as_str() {
							"detail" => refs.push((tool, "tool")),
							"read" | "write" => refs.extend(
								tool.as_array_mut()
									.into_iter()
									.flatten()
									.map(|r| (r, "tool")),
							),
							_ => {}
						}
					}
				}
				continue;
			}
			("tool", "transport") => {
				if let Some(agent) = value.get_mut("agent") {
					refs.push((agent, "agent"));
				}
				continue;
			}
			("tool", "agent") => "agent",
			("tool", "lifecycle") => {
				for (role, reference) in value.as_object_mut().into_iter().flatten() {
					if matches!(role.as_str(), "poll" | "cancel") {
						refs.push((reference, "tool"));
					}
				}
				continue;
			}
			_ => continue,
		};
		refs.push((value, kind));
	}
	refs
}
