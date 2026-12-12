//! Canonical content identities and immutable package invariants.
use super::{DependencyBinding, Installation, Version};
use crate::{
	Error, Result,
	registry::{EntityRef, Entry, Package},
	tool::ToolConfig,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
pub fn key(value: &impl Serialize) -> String {
	crate::registry::rules::digest(&serde_json::to_value(value).expect("serializable identity"))
		.trim_start_matches("sha256:")
		.to_string()
}
pub fn reference(entry: &Entry) -> EntityRef {
	EntityRef {
		id: entry.id.clone(),
		version: entry.version.clone(),
	}
}

/// Split a package or seat reference written as `id` or `id@version`. A
/// version written as `latest` is no exact version: it resolves when used.
pub fn reference_parts(reference: &str) -> (&str, Option<&str>) {
	match reference.split_once('@') {
		Some((id, version)) if !version.is_empty() && version != "latest" => (id, Some(version)),
		Some((id, _)) => (id, None),
		None => (reference, None),
	}
}
pub fn content(entry: &Entry) -> String {
	let mut entry = entry.clone();
	entry.id.clear();
	entry.version.clear();
	entry.installation = None;
	entry.binding_normalization = None;
	key(&entry)
}
pub fn rewrite(entry: &mut Entry, bindings: &[DependencyBinding], node: &str) -> Result<()> {
	fn bind(reference: &mut EntityRef, bindings: &[DependencyBinding]) -> bool {
		if let Some(binding) = bindings.iter().find(|b| b.source == *reference) {
			*reference = binding.target.clone();
			return true;
		}
		false
	}
	match entry.kind.as_str() {
		"agent" => {
			let mut c: crate::registry::bindings::AgentBindings =
				serde_json::from_value(entry.config.clone())?;
			if let Some(model) = &mut c.model {
				bind(model, bindings);
			}
			for bound in &mut c.bindings {
				let mut local = bound.target.local();
				if bind(&mut local, bindings) {
					bound.target.registry_deployment = node.into();
					bound.target.id = local.id;
					bound.target.version = local.version;
				}
			}
			entry.config = serde_json::to_value(c)?;
		}
		"tool" if crate::tool::legacy_config(&entry.config)?.is_some() => {
			let mut config = crate::tool::legacy_config(&entry.config)?.expect("legacy transport");
			if let ToolConfig::Agent { agent, .. } = &mut config {
				bind(agent, bindings);
			}
			entry.config = serde_json::to_value(config)?;
		}
		"tool" => {
			crate::nodes::DeploymentId::parse(node)?;
			let mut c: crate::tool::providers::ToolDescriptor =
				serde_json::from_value(entry.config.clone())?;
			c.registry_deployment = node.into();
			if let Some(ToolConfig::Agent { agent, .. }) = &mut c.transport {
				bind(agent, bindings);
			}
			if let Some(lifecycle) = &mut c.lifecycle {
				for reference in [&mut lifecycle.poll, &mut lifecycle.cancel] {
					let mut local = reference.local();
					if bind(&mut local, bindings) {
						reference.registry_deployment = node.into();
						reference.id = local.id;
						reference.version = local.version;
					}
				}
			}
			entry.config = serde_json::to_value(c)?;
		}
		"bundle" => {
			crate::nodes::DeploymentId::parse(node)?;
			let mut c: crate::registry::bindings::BundleConfig =
				serde_json::from_value(entry.config.clone())?;
			for reference in &mut c.members {
				let mut local = reference.local();
				if bind(&mut local, bindings) {
					reference.registry_deployment = node.into();
					reference.id = local.id;
					reference.version = local.version;
				}
			}
			entry.config = serde_json::to_value(c)?;
		}
		"memory" if entry.config.get("schema_version").is_none() => {
			let mut c: crate::memory::ProviderConfig =
				serde_json::from_value(entry.config.clone())?;
			for role in [
				&mut c.policy.extraction,
				&mut c.policy.derivation,
				&mut c.policy.reflection,
			] {
				if let crate::memory::RoleModel::Entry(reference) = role {
					bind(reference, bindings);
				}
			}
			for reference in c
				.policy
				.embedding
				.iter_mut()
				.chain([&mut c.policy.reranker, &mut c.policy.tokenizer])
			{
				bind(reference, bindings);
			}
			entry.config = serde_json::to_value(c)?;
		}
		"source" if entry.config.get("schema_version").is_none() => {
			let mut c: crate::memory::SourceConfig = serde_json::from_value(entry.config.clone())?;
			bind(&mut c.memory, bindings);
			entry.config = serde_json::to_value(c)?;
		}
		"reranker" => {
			let mut c: crate::memory::RerankerConfig =
				serde_json::from_value(entry.config.clone())?;
			if let crate::memory::RerankerConfig::Model { model } = &mut c {
				bind(model, bindings);
			}
			entry.config = serde_json::to_value(c)?;
		}
		crate::playbook::KIND => {
			// A seat's recommendation is resolved through the same bindings as
			// any other executable edge: the installing Tenant's copy has an ID
			// of its own, so the installed Playbook names that copy exactly.
			// A seat without a version matches the one binding of its Agent.
			let Some(tasks) = entry.config.get_mut("tasks").and_then(Value::as_array_mut) else {
				return Ok(());
			};
			for task in tasks {
				let Some(seats) = task
					.pointer_mut("/topology/participants")
					.and_then(Value::as_array_mut)
				else {
					continue;
				};
				for seat in seats {
					if seat.get("kind").and_then(Value::as_str) != Some("agent") {
						continue;
					}
					let Some(recommended) = seat.get("ref").and_then(Value::as_str) else {
						continue;
					};
					let (id, version) = reference_parts(recommended);
					let binding = bindings.iter().find(|binding| {
						binding.source.id == id
							&& version.is_none_or(|version| binding.source.version == version)
					});
					let Some(binding) = binding else {
						continue;
					};
					seat["ref"] = serde_json::json!(format!(
						"{}@{}",
						binding.target.id, binding.target.version
					));
				}
			}
		}
		_ => {}
	}
	// Receiving registration resolves local Decider hooks afresh; a source
	// Node's trusted normalization never travels as authority.
	entry.binding_normalization = None;
	entry.normalize_agent(node)?;
	Ok(())
}

pub fn installation_id(tenant: &str, package: &str) -> String {
	key(&(tenant, package))
}
pub fn manifest(version: &Version) -> Result<Package> {
	if format!(
		"sha256:{:x}",
		Sha256::digest(version.manifest_source.as_bytes())
	) != version.digest
	{
		return Err(conflict());
	}
	let package: Package =
		serde_json::from_str(&version.manifest_source).map_err(|_| conflict())?;
	if package.entity.kind != version.kind
		|| package.entity.version != version.version
		|| package.entity.installation.is_some()
	{
		return Err(conflict());
	}
	Ok(package)
}
fn conflict() -> Error {
	Error::Conflict("revision or immutable content changed".into())
}

#[cfg(test)]
mod tests;

pub fn prospective_installation(tenant: &str, package: &str) -> Installation {
	Installation {
		id: installation_id(tenant, package),
		tenant: tenant.into(),
		package_key: package.into(),
		latest_revision: 0,
		active_revision: None,
		activation_revision: 0,
	}
}
