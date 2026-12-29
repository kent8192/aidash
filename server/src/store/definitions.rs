use super::*;
use aidash_application::definitions::{SavedAgent, WorkspaceModel, WorkspaceSkill};
use aidash_domain::task::{AgentRef, specialist::NewSpecialist};
use serde_json::{from_value, json, to_value};

pub(super) async fn load(tx: &mut Tx, state: &mut WorkspaceState) -> Result<()> {
	let workspace_id = state.workspace.id;
	for m in WorkspaceModels::rows(tx, workspace_id.get()).await? {
		state.models.insert(
			m.name.clone(),
			WorkspaceModel {
				id: m.id,
				workspace_id,
				name: m.name,
				definition: from_value(m.definition)?,
				connection_id: m.connection_id.map(Into::into),
				enabled: m.enabled,
				created_by: m.created_by.map(Into::into),
				created_at: m.created_at,
			},
		);
	}
	for s in WorkspaceSkills::rows(tx, workspace_id.get()).await? {
		let key = format!("{}@{}", s.name, s.version);
		let entry = s.files_manifest[0]["entry"].clone();
		state.skills.insert(
			key,
			WorkspaceSkill {
				id: s.id,
				workspace_id,
				definition: from_value(entry)?,
				sha256: s.sha256,
				enabled: s.enabled,
				saved_by: s.saved_by.into(),
				created_at: s.created_at,
			},
		);
	}
	for a in WorkspaceAgents::rows(tx, workspace_id.get()).await? {
		if a.task_id.is_some() {
			continue;
		}
		let agent = AgentRef {
			agent_id: a.agent_id,
			agent_version: a.agent_version,
		};
		let definition = NewSpecialist {
			agent: agent.clone(),
			name: from_value(a.definition["name"].clone())?,
			instructions: from_value(a.definition["instructions"].clone())?,
			uses: from_value(a.definition["uses"].clone())?,
		};
		state.agents.insert(
			agent,
			SavedAgent {
				id: a.id,
				workspace_id,
				definition,
				created_by_run_id: a.created_by_run_id.map(Into::into),
				saved_by: a
					.saved_by
					.ok_or_else(|| Error::Internal("Missing Agent author".into()))?
					.into(),
				created_at: a.created_at,
			},
		);
	}
	Ok(())
}

pub(super) async fn save(
	tx: &mut Tx,
	before: &WorkspaceState,
	state: &WorkspaceState,
	new_agent: Option<(uuid::Uuid, serde_json::Value)>,
) -> Result<()> {
	let workspace_id = state.workspace.id.get();
	for (k, m) in &state.models {
		let record = WorkspaceModels {
			id: m.id,
			workspace_id,
			name: m.name.clone(),
			provider: m.definition.provider.clone(),
			model: m.definition.model_id.clone(),
			connection_id: m.connection_id.map(|id| id.get()),
			uses_plan_connection: m.definition.uses_plan_connection(),
			definition: to_value(&m.definition)?,
			enabled: m.enabled,
			created_by: m.created_by.map(|p| p.get()),
			created_at: m.created_at,
			updated_at: m.created_at,
		};
		match before.models.get(k) {
			None => record.add(tx).await?,
			Some(old) if old.enabled != m.enabled => record.put(tx).await?,
			_ => {}
		}
	}
	for (k, s) in &state.skills {
		let d = &s.definition;
		let record = WorkspaceSkills {
			id: s.id,
			workspace_id,
			name: d.id.clone(),
			version: d.version.clone(),
			description: d.description.values().next().cloned().unwrap_or_default(),
			instructions: from_value(d.config["instructions"].clone())?,
			files_manifest: json!([{"entry":d}]),
			sha256: s.sha256.clone(),
			enabled: s.enabled,
			saved_by: s.saved_by.get(),
			created_at: s.created_at,
			updated_at: s.created_at,
		};
		match before.skills.get(k) {
			None => record.add(tx).await?,
			Some(old) if old.enabled != s.enabled => record.put(tx).await?,
			_ => {}
		}
	}
	for (agent, a) in &state.agents {
		if before.agents.contains_key(agent) {
			continue;
		}
		let d = &a.definition;
		let mut definition = json!({"name":d.name,"instructions":d.instructions,"uses":d.uses});
		if let Some((_, extra)) = new_agent.as_ref().filter(|(id, _)| *id == a.id) {
			for key in ["description", "removed_default_tools"] {
				if let Some(value) = extra.get(key) {
					definition[key] = value.clone();
				}
			}
		}
		WorkspaceAgents {
			id: a.id,
			workspace_id,
			agent_id: agent.agent_id.clone(),
			agent_version: agent.agent_version.clone(),
			task_id: None,
			definition,
			created_by_run_id: a.created_by_run_id.map(|id| id.get()),
			saved_by: Some(a.saved_by.get()),
			created_at: a.created_at,
		}
		.add(tx)
		.await?;
	}
	Ok(())
}
