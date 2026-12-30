//! The items of a Tenant as the Configurator and its people read them. The fields are those of the
//! HTTP API. None of the rows here holds a Secret, so none can show up.
use super::Person;
use crate::{
	registry::{Registry, TenantAgent, TenantConnection, TenantModel, TenantSkill},
	script_tools::ScriptVersion,
};
use aidash_domain::{TenantMembership, TenantPlugin, Workspace, registry::Localized};
use serde_json::{Value, json};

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
	if let Some(limit) = item["monthly_budget_nanocredits"].as_i64() {
		line.push_str(&format!(" · {} credits a month", credits(limit)));
	}
	if let Some(used) = item["usage"]["settled_nanocredits"].as_i64() {
		line.push_str(&format!(" · {} credits used this month", credits(used)));
	}
	if item["enabled"] == false {
		line.push_str(" · off");
	}
	line
}

fn credits(nanocredits: i64) -> String {
	const ONE: u64 = 1_000_000_000;
	let (whole, rest) = (
		nanocredits.unsigned_abs() / ONE,
		nanocredits.unsigned_abs() % ONE,
	);
	let sign = if nanocredits < 0 { "-" } else { "" };
	let text = format!("{sign}{whole}.{rest:09}");
	text.trim_end_matches('0').trim_end_matches('.').to_owned()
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
		"monthly_budget_nanocredits": row.monthly_budget_nanocredits,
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
