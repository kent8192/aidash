//! Discovery tools: `list_workspaces`, `list_agents`, `get_agent`.

use super::{paginate_items, resolve_arg_workspace};
use crate::{
	Store,
	identity::mcp_token::AuthenticatedMcpClient,
	mcp::auth::{ToolError, accessible_workspaces},
};
use aidash_application::{OutsideTx, registry::TenantAgent};
use aidash_domain::{AgentEngine, WorkspaceId};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn is_disallowed_agent(agent: &TenantAgent) -> bool {
	let id = agent.definition.agent.agent_id.as_str();
	matches!(
		id,
		"goal_judge" | "dreaming" | "tenant_configurator" | "configurator"
	) || agent
		.definition
		.name
		.eq_ignore_ascii_case("Tenant Configurator")
}

fn agent_summary(
	agent: &TenantAgent,
	skills: &BTreeMap<String, aidash_application::registry::TenantSkill>,
	include_instructions: bool,
) -> Value {
	let def = &agent.definition;
	let model_id = match &def.engine {
		AgentEngine::InternalModel { model_id } => Some(model_id),
		AgentEngine::ExternalAcp { .. } => None,
	};
	let skill_ids: Vec<_> = def
		.uses
		.skills
		.iter()
		.filter_map(|key| skills.get(key).map(|skill| skill.id))
		.collect();
	let mut obj = json!({
		"id": def.agent.agent_id,
		"version": def.agent.agent_version,
		"name": def.name,
		"description": agent.description,
		"engine": def.engine,
		"model_id": model_id,
		"skill_ids": skill_ids,
		"plugin_ids": def.uses.plugins,
		"base_image": def.uses.base_image.unwrap_or_default(),
		"created_at": agent.created_at,
	});
	if include_instructions {
		obj["instructions"] = json!(def.instructions);
		obj["removed_default_tools"] = json!(agent.removed_default_tools);
	}
	obj
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListWorkspacesArgs {
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn list_workspaces(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ListWorkspacesArgs = serde_json::from_value(args)?;
	let accessible = accessible_workspaces(store, outside, client).await?;
	let items = accessible
		.into_iter()
		.map(|ws| ws.summary_json())
		.collect::<Vec<_>>();
	paginate_items(
		"workspaces",
		items,
		input.cursor.as_deref(),
		input.limit,
		serde_json::Map::new(),
	)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListAgentsArgs {
	workspace_id: Option<WorkspaceId>,
	cursor: Option<String>,
	limit: Option<usize>,
}

pub async fn list_agents(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: ListAgentsArgs = serde_json::from_value(args)?;
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let items = store
		.read_workspace(outside, ws.workspace.id, move |state, _| {
			state.access(person)?;
			let mut agents = state.offered_agents();
			agents.retain(|agent| !is_disallowed_agent(agent));
			agents.sort_by(|a, b| {
				a.definition.name.cmp(&b.definition.name).then_with(|| {
					a.definition
						.agent
						.agent_id
						.cmp(&b.definition.agent.agent_id)
				})
			});
			Ok(agents
				.into_iter()
				.map(|agent| agent_summary(agent, &state.registry.skills, false))
				.collect::<Vec<_>>())
		})
		.await?;
	let mut extra = serde_json::Map::new();
	extra.insert("workspace_id".into(), json!(ws.workspace.id));
	paginate_items("agents", items, input.cursor.as_deref(), input.limit, extra)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetAgentArgs {
	workspace_id: Option<WorkspaceId>,
	agent_id: String,
	agent_version: Option<String>,
}

pub async fn get_agent(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	args: Value,
) -> Result<Value, ToolError> {
	let input: GetAgentArgs = serde_json::from_value(args)?;
	if matches!(
		input.agent_id.as_str(),
		"goal_judge" | "dreaming" | "tenant_configurator" | "configurator"
	) {
		return Err(ToolError::new("not_found", "Agent not found in Workspace."));
	}
	let ws = resolve_arg_workspace(store, outside, client, input.workspace_id).await?;
	let person = client.identity_id;
	let agent_id = input.agent_id;
	let agent_version = input.agent_version;
	let detail = store
		.read_workspace(outside, ws.workspace.id, move |state, _| {
			state.access(person)?;
			let found = state
				.offered_agents()
				.into_iter()
				.find(|agent| {
					!is_disallowed_agent(agent)
						&& agent.definition.agent.agent_id == agent_id
						&& agent_version
							.as_deref()
							.is_none_or(|ver| agent.definition.agent.agent_version == ver)
				})
				.ok_or_else(|| aidash_application::Error::NotFound("Agent".into()))?;
			Ok(agent_summary(found, &state.registry.skills, true))
		})
		.await?;
	Ok(json!({
		"workspace_id": ws.workspace.id,
		"agent": detail,
	}))
}
