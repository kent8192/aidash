//! The items of a Tenant as the Configurator and its people read them. The fields are those of the
//! HTTP API. None of the rows here holds a Secret, so none can show up.
use super::Person;
use crate::{
	registry::{Registry, TenantAgent, TenantConnection, TenantModel, TenantSkill},
	script_tools::ScriptVersion,
};
use aidash_domain::{
	TenantMembership, TenantPlugin, Workspace,
	agent_plugin::PluginFile,
	custom_image::{ImageApproval, TenantImage},
	dependency_policy::{DependencyPolicy, PolicyException},
	registry::Localized,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

/// How much text of a Plugin's files one item shows.
const MAX_FILES_BYTES: usize = 256 * 1024;

/// What makes an item long. A list leaves it out.
const LONG: [&str; 5] = [
	"instructions",
	"source_code",
	"test_cases",
	"input_schema",
	"output_schema",
];

pub(super) fn brief(mut item: Value) -> Value {
	if let Some(fields) = item.as_object_mut() {
		fields.retain(|field, _| !LONG.contains(&field.as_str()));
	}
	item
}

/// What people call an item.
pub(super) fn title(item: &Value) -> &str {
	["label", "name", "display_name", "email", "identity_id"]
		.iter()
		.find_map(|field| item[field].as_str())
		.unwrap_or_default()
}

/// One item in one line of Markdown.
pub(super) fn line(item: &Value) -> String {
	let mut line = format!("- **{}**", title(item));
	for field in ["slug", "provider", "role", "state", "description"] {
		if let Some(text) = item[field].as_str().filter(|text| !text.is_empty()) {
			line.push_str(" · ");
			line.push_str(text.lines().next().unwrap_or_default());
		}
	}
	if item["enabled"] == false {
		line.push_str(" · off");
	}
	line
}

fn localized(names: &Localized) -> &str {
	names
		.get("en")
		.or_else(|| names.values().next())
		.map_or("", String::as_str)
}

pub(super) fn connection(row: &TenantConnection) -> Value {
	json!({
		"id": row.id(),
		"name": row.name,
		"provider": row.provider,
		"account": row.account,
		"destinations": row.scope.destinations,
		"operations": row.scope.operations,
		"workspace_scope": row.scope.workspace_scope,
		"state": row.state,
	})
}

pub(super) fn model(row: &TenantModel) -> Value {
	json!({
		"id": row.id,
		"slug": row.definition.model_id,
		"label": row.name,
		"provider": row.definition.provider,
		"source": row.source(),
		"enabled": row.enabled,
	})
}

pub(super) fn skill(row: &TenantSkill) -> Value {
	json!({
		"id": row.id,
		"version": row.definition.version,
		"name": localized(&row.definition.name),
		"description": localized(&row.definition.description),
		"instructions": row.definition.config["instructions"],
	})
}

pub(super) fn agent(row: &TenantAgent, registry: &Registry) -> Value {
	let skills: Vec<_> = row
		.definition
		.uses
		.skills
		.iter()
		.filter_map(|pin| registry.skills.get(pin))
		.map(|skill| skill.id)
		.collect();
	json!({
		"id": row.definition.agent.agent_id,
		"version": row.definition.agent.agent_version,
		"name": row.definition.name,
		"description": row.description,
		"instructions": row.definition.instructions,
		"engine": row.definition.engine,
		"base_image": row.definition.uses.base_image,
		"skill_ids": skills,
		"plugin_ids": row.definition.uses.plugins,
		"removed_default_tools": row.removed_default_tools,
	})
}

pub(super) fn plugin(row: &TenantPlugin) -> Value {
	json!({
		"id": row.id,
		"name": row.package.name,
		"version": row.package.version,
		"source": row.package.source,
		"skills": row.package.skills,
		"servers": row.package.servers.keys().collect::<Vec<_>>(),
		"enabled": row.enabled,
		"keeps_data": row.keeps_data,
		"last_check": row.last_check.as_ref().map(|report| json!({
			"passed": report.passed(),
			"problems": report.problems,
			"checked_at": report.checked_at,
		})),
	})
}

/// The same with its files. `text` is missing where a file is no text, or where there is no room.
pub(super) fn plugin_with(row: &TenantPlugin, files: &[PluginFile]) -> Value {
	let mut room = MAX_FILES_BYTES;
	let files: Vec<_> = files
		.iter()
		.map(|file| {
			let text = std::str::from_utf8(&file.bytes)
				.ok()
				.filter(|text| text.len() <= room && !text.contains('\0'));
			room -= text.map_or(0, str::len);
			json!({"path": file.path, "size_bytes": file.bytes.len(), "text": text})
		})
		.collect();
	let mut item = plugin(row);
	item["files"] = json!(files);
	item
}

pub(super) fn script(row: &ScriptVersion) -> Value {
	json!({
		"id": row.id,
		"name": row.reference.id,
		"version": row.reference.version,
		"description": row.description,
		"language": row.config.language,
		"source_code": row.config.source,
		"test_cases": row.config.examples,
		"input_schema": row.config.input_schema,
		"output_schema": row.config.output_schema,
		"declared_effects": row.config.declared_effects,
		"replay": row.config.replay,
	})
}

pub(super) fn workspace(row: &Workspace) -> Value {
	json!({
		"id": row.id,
		"slug": row.slug,
		"label": row.label,
		"access_mode": row.access_mode,
		"dreaming_enabled": row.dreaming_enabled,
		"network": row.network,
	})
}

pub(super) fn member(row: &TenantMembership, person: Option<&Person>) -> Value {
	json!({
		"identity_id": row.identity_id,
		"display_name": person.and_then(|person| person.display_name.as_deref()),
		"email": person.and_then(|person| person.email.as_deref()),
		"role": row.role,
		"joined_at": row.joined_at,
	})
}

pub(super) fn image(row: &TenantImage) -> Value {
	json!({
		"id": row.id,
		"name": row.name,
		"reference": row.source.sanitized_reference(),
		"digest": row.digest,
		"state": row.status.kind_name(),
		"platforms": row.platforms,
		"size_bytes": row.size_bytes,
		"is_public": row.is_public,
		"decision": row.decision,
		"withdrawal": row.withdrawal,
		"removed_at": row.removed_at,
		"created_at": row.created_at,
	})
}

pub(super) fn image_approval(row: &ImageApproval) -> Value {
	json!({
		"workspace_id": row.workspace_id,
		"image_id": row.image_id,
		"digest": row.digest,
		"approved_by": row.approved_by,
		"acknowledged": row.acknowledged,
		"approved_at": row.approved_at,
		"withdrawn_at": row.withdrawn_at,
	})
}

pub(super) fn dependency_policy(policy: &DependencyPolicy, now: DateTime<Utc>) -> Value {
	let live_exceptions: Vec<_> = policy
		.exceptions
		.values()
		.filter(|ex| ex.is_live(now))
		.collect();
	json!({
		"name": "Dependency policy",
		"state": format!("revision {}, {} live exceptions", policy.revision, live_exceptions.len()),
		"revision": policy.revision,
		"deployment": policy.deployment,
		"tenant": policy.tenant,
		"effective": policy.effective(),
		"exceptions": live_exceptions,
	})
}

pub(super) fn dependency_exception(row: &PolicyException) -> Value {
	json!({
		"id": row.id,
		"rule": row.rule,
		"scope": row.scope,
		"reason": row.reason,
		"approved_by": row.approved_by,
		"approved_at": row.approved_at,
		"expires_at": row.expires_at,
		"revoked_at": row.revoked_at,
	})
}
