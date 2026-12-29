//! Canonical content identities and immutable package invariants.
use super::{DependencyBinding, Installation, Version};
use crate::{
	Error, Result,
	ids::WorkspaceId,
	registry::{
		EntityRef, Entry, Package,
		bindings::{AgentBindings, BundleConfig, QualifiedRef},
		rules,
	},
	tool::providers::ToolDescriptor,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

pub fn key(value: &impl Serialize) -> String {
	rules::digest(&serde_json::to_value(value).expect("serializable identity"))
		.trim_start_matches("sha256:")
		.to_string()
}

pub fn reference(entry: &Entry) -> EntityRef {
	entry.into()
}

pub fn content(entry: &Entry) -> String {
	let mut entry = entry.clone();
	entry.id.clear();
	entry.version.clear();
	entry.installation = None;
	entry.binding_normalization = None;
	key(&entry)
}

/// Resolve the published references to their exact versions in the installing Workspace.
/// Recompute Agent bindings here so the publisher's defaults cannot override local ones.
pub fn rewrite(entry: &mut Entry, bindings: &[DependencyBinding]) -> Result<()> {
	let replacement = |source: &EntityRef| {
		bindings
			.iter()
			.find(|b| b.source == *source)
			.map(|b| b.target.clone())
	};
	let bind = |reference: &mut QualifiedRef| {
		if let Some(target) = replacement(&reference.local()) {
			*reference = target.into();
		}
	};
	match entry.kind.as_str() {
		"agent" => {
			let mut agent: AgentBindings = serde_json::from_value(entry.config.clone())?;
			if let Some(model) = &mut agent.model
				&& let Some(target) = replacement(model)
			{
				*model = target;
			}
			for binding in &mut agent.bindings {
				bind(&mut binding.target);
			}
			entry.config = serde_json::to_value(agent)?;
		}
		"tool" => {
			let mut descriptor: ToolDescriptor = serde_json::from_value(entry.config.clone())?;
			if let Some(lifecycle) = &mut descriptor.lifecycle {
				bind(&mut lifecycle.poll);
				bind(&mut lifecycle.cancel);
			}
			descriptor.validate()?;
			entry.config = serde_json::to_value(descriptor)?;
		}
		"bundle" => {
			let mut bundle: BundleConfig = serde_json::from_value(entry.config.clone())?;
			for member in &mut bundle.members {
				bind(member);
			}
			bundle.validate()?;
			entry.config = serde_json::to_value(bundle)?;
		}
		kind if rules::registry_kind(kind) => {}
		_ => return Err(Error::Invalid("unsupported package kind".into())),
	}
	entry.binding_normalization = None;
	entry.normalize_agent()
}

pub fn installation_id(workspace_id: WorkspaceId, package: &str) -> String {
	key(&(workspace_id, package))
}

pub fn prospective_installation(workspace_id: WorkspaceId, package: &str) -> Installation {
	Installation {
		id: installation_id(workspace_id, package),
		workspace_id,
		package_key: package.into(),
		latest_revision: 0,
		active_revision: None,
		activation_revision: 0,
	}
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
		|| !(rules::registry_kind(&version.kind) || version.kind == crate::duties::templates::KIND)
	{
		return Err(conflict());
	}
	super::publication::validate_metadata(
		&version.package_id,
		&package.author,
		package.dependencies.len(),
		package.permissions.len(),
	)?;
	Ok(package)
}

fn conflict() -> Error {
	Error::Conflict("revision or immutable content changed".into())
}

#[cfg(test)]
mod tests;
