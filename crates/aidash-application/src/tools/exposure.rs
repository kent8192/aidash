//! Deferred exposure tools: discovery, Load and Skill asset reads over the
//! Run's Discoverable capabilities. They never mutate the Run; Load returns an
//! `exposure_update` that the Executor stages for the next request.
use super::{ToolContext, agent_plugin::pinned_specifications, required};
use crate::{Error, Result};
use aidash_domain::tool::KnowledgeRefusal;
use aidash_domain::{
	Run,
	exposure::{self, Capability, CapabilityIdentity, CapabilityKind, DirectSkill},
	provider::ToolSpec,
	registry::{AgentConfig, rules},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The Discoverable capabilities of a `deferred@1` Run.
pub fn catalog(
	run: &Run,
	specifications: &BTreeMap<String, ToolSpec>,
	direct: &[DirectSkill],
) -> Result<Vec<Capability>> {
	let snapshot = run
		.context
		.binding_snapshot
		.as_ref()
		.ok_or_else(|| Error::Invalid("Run has no admitted Binding snapshot".into()))?;
	let _ = AgentConfig::from_snapshot(snapshot)?.exposure_policy()?;
	Ok(exposure::catalog(
		snapshot,
		specifications,
		direct,
		run.context.plugin_tools.as_ref(),
	)?)
}

pub(super) async fn invoke(
	outside: &mut crate::OutsideTx,
	name: &str,
	ctx: &ToolContext<'_>,
	input: Value,
) -> Result<Value> {
	let direct = ctx.operations.direct_skills(outside).await?;
	if name == "skill_asset_read" {
		// Tool specifications never affect Skill aliases.
		let catalog = catalog(ctx.run, &BTreeMap::new(), &direct)?;
		return asset(outside, ctx, &catalog, &input).await;
	}
	// A plugin tool belongs to no Binding: the Run's pin supplies it, exactly as dispatch does.
	let mut specifications = ctx.operations.binding_specifications().await?;
	specifications.extend(pinned_specifications(ctx.run.context.plugin_tools.as_ref()));
	let mut intrinsic = ctx
		.operations
		.intrinsic_subnode_specifications(outside)
		.await?;
	specifications.extend(intrinsic.clone());
	ctx.operations
		.filter_exposure_specifications(outside, &mut specifications)
		.await?;
	intrinsic.retain(|alias, _| specifications.contains_key(alias));
	let mut catalog = catalog(ctx.run, &specifications, &direct)?;
	let snapshot = ctx
		.run
		.context
		.binding_snapshot
		.as_ref()
		.ok_or_else(|| Error::Invalid("Run has no admitted Binding snapshot".into()))?;
	exposure::include_subnode_intrinsics(snapshot, &mut catalog, &intrinsic)?;
	// Earlier Load results of this response are staged, not exposed.
	let state = &ctx.run.context.exposure.effective();
	Ok(match name {
		"capability_search" => exposure::search_with_digest(
			&catalog,
			state,
			input["query"].as_str().unwrap_or_default(),
			input["cursor"].as_str(),
			exposure::snapshot_includes_digest(snapshot, name),
		)?,
		"capability_describe" => exposure::describe_with_digest(
			&catalog,
			required(&input, "alias")?,
			exposure::snapshot_includes_digest(snapshot, name),
		)?,
		"capability_load" => exposure::load(
			&catalog,
			state,
			required(&input, "alias")?,
			optional_digest(&input)?,
			ctx.run.step,
		)?,
		_ => return Err(Error::Invalid("unknown tool".into())),
	})
}

fn optional_digest(input: &Value) -> Result<Option<&str>> {
	match input.get("digest") {
		None | Some(Value::Null) => Ok(None),
		Some(value) => value
			.as_str()
			.map(Some)
			.ok_or_else(|| Error::Invalid("digest must be a string".into())),
	}
}

/// Read one packaged file of a Registry or direct Skill, keyed by its
/// capability alias (with optional digest check). Binary files return metadata only.
async fn asset(
	outside: &mut crate::OutsideTx,
	ctx: &ToolContext<'_>,
	catalog: &[Capability],
	input: &Value,
) -> Result<Value> {
	let alias = required(input, "alias")?;
	let digest = optional_digest(input)?;
	let path = required(input, "path")?;
	let capability = catalog
		.iter()
		.find(|capability| capability.alias == alias && capability.kind == CapabilityKind::Skill)
		.ok_or_else(|| Error::ToolRefused(KnowledgeRefusal::CapabilityUnknown.boxed()))?;
	if digest.is_some_and(|digest| capability.digest != digest) {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::CapabilityChanged.boxed(),
		));
	}
	rules::validate_path(path)?;
	let metadata = capability.detail["files"]
		.as_array()
		.and_then(|files| files.iter().find(|file| file["path"] == path))
		.cloned()
		.ok_or_else(|| Error::ToolRefused(KnowledgeRefusal::SkillFileUnavailable.boxed()))?;
	// Only OnDemand direct Sources advertise their main body as an asset.
	// Read it after this exact capability was active in the request; a Load
	// staged by an earlier call in this response takes effect next request.
	if path == "SKILL.md"
		&& matches!(capability.identity, CapabilityIdentity::DirectSkill { .. })
		&& !ctx.run.context.exposure.loaded.iter().any(|loaded| {
			loaded.identity == capability.identity
				&& loaded.digest == capability.digest
				&& loaded.kind == CapabilityKind::Skill
		}) {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::CapabilityNotLoaded.boxed(),
		));
	}
	// A declared base64 asset is binary whatever its decoded bytes are.
	let bytes = match &capability.identity {
		CapabilityIdentity::Registry(reference) => {
			let binding = ctx
				.run
				.context
				.binding_snapshot
				.as_ref()
				.and_then(|snapshot| {
					snapshot
						.bindings
						.iter()
						.find(|binding| &binding.identity == reference)
				})
				.ok_or_else(|| Error::ToolRefused(KnowledgeRefusal::CapabilityUnknown.boxed()))?;
			let file = rules::skill_files(&binding.definition)?
				.into_iter()
				.find(|file| file.path == path)
				.ok_or_else(|| {
					Error::ToolRefused(KnowledgeRefusal::SkillFileUnavailable.boxed())
				})?;
			(file.encoding.as_deref() != Some("base64")).then(|| file.content.into_bytes())
		}
		CapabilityIdentity::DirectSkill { skill_id, .. } => {
			ctx.operations
				.direct_skill_file(outside, *skill_id, &capability.digest, path)
				.await?
		}
		CapabilityIdentity::AgentPluginTool { .. } => {
			return Err(Error::ToolRefused(
				KnowledgeRefusal::CapabilityUnknown.boxed(),
			));
		}
	};
	let Some(text) = bytes
		.as_deref()
		.and_then(|bytes| std::str::from_utf8(bytes).ok())
	else {
		return Ok(json!({
			"alias": alias,
			"path": path,
			"metadata": metadata,
			"encoding": "binary",
			"truncated": false,
		}));
	};
	let byte_limit = ctx.operations.skill_read_bytes()?;
	let offset = input["offset"].as_u64().unwrap_or(0) as usize;
	let max_chars = input["max_chars"]
		.as_u64()
		.map_or(byte_limit, |value| value as usize);
	let (content, next) =
		crate::capabilities::skills::text_chunk(text, offset, max_chars, byte_limit)?;
	Ok(json!({
		"alias": alias,
		"path": path,
		"offset": offset,
		"content": content,
		"next_offset": next,
		"truncated": next.is_some(),
	}))
}

#[cfg(test)]
mod tests;
