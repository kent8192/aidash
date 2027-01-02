//! The Registry rows of one Tenant. A Workspace reads them, and only a transaction of the
//! Tenant writes them.
use super::*;
use crate::identity::{LOCAL_CREDENTIAL, purge_credential};
use aidash_application::registry::{
	ConnectionState, Registry, Subscription, TenantAgent, TenantConnection, TenantModel,
	TenantSkill,
};
use aidash_domain::{
	ConnectionScope, Tenant, TenantId, TenantKind,
	ids::ConnectionId,
	task::{AgentRef, specialist::NewSpecialist},
};
use serde_json::{Value, from_value, json, to_value};

/// Where the object store keeps the files of a Tenant's Registry, such as Plugin packages. The
/// store separates objects by Workspace, and no Workspace has the id of a Tenant.
pub(crate) fn files_of(tenant: TenantId) -> WorkspaceId {
	tenant.get().into()
}

fn text<T: serde::Serialize>(value: T) -> Result<String> {
	match to_value(value)? {
		Value::String(text) => Ok(text),
		_ => Err(Error::Internal("Expected a text value".into())),
	}
}

pub(crate) fn connection(row: TenantConnections) -> Result<TenantConnection> {
	Ok(TenantConnection {
		scope: ConnectionScope {
			connection_id: row.id.into(),
			tenant_id: row.tenant_id.into(),
			workspace_scope: from_value(row.workspace_scope)?,
			destinations: from_value(row.destinations)?,
			operations: from_value(row.operations)?,
			revoked_at: row.revoked_at,
		},
		name: row.name,
		provider: row.provider,
		account: row.account,
		state: from_value(json!(row.state))?,
		created_by: row.created_by.map(Into::into),
		created_at: row.created_at,
		updated_at: row.updated_at,
	})
}

fn agent(row: TenantAgents) -> Result<TenantAgent> {
	let mut definition = row.definition;
	Ok(TenantAgent {
		id: row.id,
		tenant_id: row.tenant_id.into(),
		definition: NewSpecialist {
			agent: AgentRef {
				agent_id: row.agent_id,
				agent_version: row.agent_version,
			},
			name: row.name,
			instructions: from_value(definition["instructions"].take())?,
			engine: from_value(row.engine)?,
			uses: from_value(definition["uses"].take())?,
		},
		description: row.description,
		removed_default_tools: from_value(definition["removed_default_tools"].take())?,
		created_by_run_id: row.created_by_run_id.map(Into::into),
		saved_by: row.saved_by.into(),
		created_at: row.created_at,
	})
}

pub(super) async fn load(tx: &mut Tx, tenant: &Tenant) -> Result<Registry> {
	let id = tenant.id.get();
	let mut registry = Registry::default();
	for row in TenantConnections::rows(tx, id).await? {
		registry.connections.insert(row.id.into(), connection(row)?);
	}
	for row in TenantModels::rows(tx, id).await? {
		registry.models.insert(
			row.id,
			TenantModel {
				id: row.id,
				tenant_id: tenant.id,
				name: row.name,
				connection_id: row.connection_id.map(Into::into),
				definition: from_value(row.definition)?,
				enabled: row.enabled,
				created_by: row.created_by.map(Into::into),
				created_at: row.created_at,
			},
		);
	}
	for row in TenantSkills::rows(tx, id).await? {
		registry.skills.insert(
			format!("{}@{}", row.skill_id, row.version),
			TenantSkill {
				id: row.id,
				tenant_id: tenant.id,
				definition: from_value(row.definition)?,
				sha256: row.sha256,
				enabled: row.enabled,
				saved_by: row.saved_by.into(),
				created_at: row.created_at,
			},
		);
	}
	for row in TenantAgents::rows(tx, id).await? {
		let agent = agent(row)?;
		registry
			.agents
			.insert(agent.definition.agent.clone(), agent);
	}
	registry.enabled_plugins = TenantPlugins::rows(tx, id)
		.await?
		.into_iter()
		.filter(|row| row.enabled && row.saved_by.is_some())
		.map(|row| row.id.into())
		.collect();
	if tenant.kind == TenantKind::Personal {
		if PlanConnections::rows(tx, id)
			.await?
			.iter()
			.any(|row| row.state == "active")
		{
			registry.subscriptions.insert(Subscription::ChatgptPlan);
		}
		for row in ExternalAgentProfiles::rows(tx, id).await? {
			if row.state == "active" && row.harness == "claude_code" {
				registry.subscriptions.insert(Subscription::ExternalAgent(
					aidash_domain::external_agent::Harness::ClaudeCode,
				));
			}
		}
	}
	Ok(registry)
}

fn new_connection(new: &TenantConnection) -> Result<TenantConnections> {
	Ok(TenantConnections {
		id: new.id().get(),
		tenant_id: new.scope.tenant_id.get(),
		name: new.name.clone(),
		provider: new.provider.clone(),
		account: new.account.clone(),
		destinations: to_value(&new.scope.destinations)?,
		operations: to_value(&new.scope.operations)?,
		workspace_scope: to_value(&new.scope.workspace_scope)?,
		state: text(new.state)?,
		credential_resource: None,
		settings: json!({}),
		revision: 1,
		access_expires_at: None,
		refresh_expires_at: None,
		refresh_state: "idle".into(),
		refresh_generation: 1,
		refresh_owner: None,
		refresh_lease_until: None,
		refresh_base_revision: None,
		refresh_intent_version: None,
		revoked_at: new.scope.revoked_at,
		created_by: new.created_by.map(|person| person.get()),
		created_at: new.created_at,
		updated_at: new.updated_at,
	})
}

async fn stored_connection(
	tx: &mut Tx,
	tenant: TenantId,
	id: ConnectionId,
) -> Result<TenantConnections> {
	TenantConnections::objects()
		.filter(TenantConnections::field_tenant_id().eq(tenant.get()))
		.filter(TenantConnections::field_id().eq(id.get()))
		.all_with_executor(tx)
		.await?
		.pop()
		.ok_or_else(|| Error::NotFound("Connection".into()))
}

impl Store {
	/// The service refused the key of a call that began at `asked`. A Worker says so too, and it
	/// may not read the rest of a Tenant.
	pub(crate) async fn connection_refused(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		id: ConnectionId,
		asked: DateTime<Utc>,
	) -> app::Result<()> {
		self.in_tenant(outside, tenant, async |tx| {
			let known = connection(stored_connection(tx, tenant, id).await?)?;
			let mut connection = known.clone();
			connection.refused(asked, clock(tx).await?);
			if connection == known {
				return Ok(());
			}
			save_connection(tx, &connection).await
		})
		.await
	}
}

/// The credential and the state of its refresh belong to `identity`. They stay in the row, except
/// that a revoked Connection keeps neither.
async fn save_connection(tx: &mut Tx, new: &TenantConnection) -> Result<()> {
	let stored = stored_connection(tx, new.scope.tenant_id, new.id()).await?;
	let mut row = TenantConnections {
		credential_resource: stored.credential_resource,
		settings: stored.settings,
		revision: stored.revision + 1,
		access_expires_at: stored.access_expires_at,
		refresh_expires_at: stored.refresh_expires_at,
		refresh_state: stored.refresh_state,
		refresh_generation: stored.refresh_generation,
		refresh_owner: stored.refresh_owner,
		refresh_lease_until: stored.refresh_lease_until,
		refresh_base_revision: stored.refresh_base_revision,
		refresh_intent_version: stored.refresh_intent_version,
		created_at: stored.created_at,
		..new_connection(new)?
	};
	if new.state != ConnectionState::Revoked {
		return row.put(tx).await;
	}
	// A broker still has to erase what it keeps elsewhere, and finds it by this reference.
	let resource = row
		.credential_resource
		.take_if(|name| name.starts_with(LOCAL_CREDENTIAL));
	row.access_expires_at = None;
	row.refresh_expires_at = None;
	row.refresh_state = "idle".into();
	row.refresh_generation += 1;
	row.refresh_owner = None;
	row.refresh_lease_until = None;
	row.refresh_base_revision = None;
	row.refresh_intent_version = None;
	row.put(tx).await?;
	if let Some(resource) = resource {
		purge_credential(tx, new.scope.tenant_id, &resource).await?;
	}
	Ok(())
}

fn model_row(model: &TenantModel) -> Result<TenantModels> {
	Ok(TenantModels {
		id: model.id,
		tenant_id: model.tenant_id.get(),
		name: model.name.clone(),
		connection_id: model.connection_id.map(|id| id.get()),
		definition: to_value(&model.definition)?,
		enabled: model.enabled,
		created_by: model.created_by.map(|person| person.get()),
		created_at: model.created_at,
	})
}

fn skill_row(skill: &TenantSkill) -> Result<TenantSkills> {
	Ok(TenantSkills {
		id: skill.id,
		tenant_id: skill.tenant_id.get(),
		skill_id: skill.definition.id.clone(),
		version: skill.definition.version.clone(),
		definition: to_value(&skill.definition)?,
		sha256: skill.sha256.clone(),
		enabled: skill.enabled,
		saved_by: skill.saved_by.get(),
		created_at: skill.created_at,
	})
}

fn agent_row(agent: &TenantAgent) -> Result<TenantAgents> {
	let definition = &agent.definition;
	Ok(TenantAgents {
		id: agent.id,
		tenant_id: agent.tenant_id.get(),
		agent_id: definition.agent.agent_id.clone(),
		agent_version: definition.agent.agent_version.clone(),
		name: definition.name.clone(),
		description: agent.description.clone(),
		engine: to_value(&definition.engine)?,
		definition: json!({
			"instructions": definition.instructions,
			"uses": definition.uses,
			"removed_default_tools": agent.removed_default_tools,
		}),
		saved_by: agent.saved_by.get(),
		created_by_run_id: agent.created_by_run_id.map(|run| run.get()),
		created_at: agent.created_at,
	})
}

pub(super) async fn save(
	tx: &mut Tx,
	tenant: TenantId,
	before: &Registry,
	registry: &Registry,
) -> Result<()> {
	// Each belongs to the Tenant whose rows are locked, whatever the change put there.
	if registry
		.connections
		.values()
		.map(|connection| connection.scope.tenant_id)
		.chain(registry.models.values().map(|model| model.tenant_id))
		.chain(registry.skills.values().map(|skill| skill.tenant_id))
		.chain(registry.agents.values().map(|agent| agent.tenant_id))
		.any(|id| id != tenant)
	{
		return Err(Error::Internal("A Registry entry of another Tenant".into()));
	}
	for (id, connection) in &registry.connections {
		match before.connections.get(id) {
			None => new_connection(connection)?.add(tx).await?,
			Some(old) if old != connection => save_connection(tx, connection).await?,
			_ => {}
		}
	}
	for (id, model) in &registry.models {
		let row = model_row(model)?;
		match before.models.get(id).map(model_row).transpose()? {
			None => row.add(tx).await?,
			Some(old) if old != row => row.put(tx).await?,
			_ => {}
		}
	}
	for (key, skill) in &registry.skills {
		match before.skills.get(key) {
			None => skill_row(skill)?.add(tx).await?,
			Some(old) if old != skill => skill_row(skill)?.put(tx).await?,
			_ => {}
		}
	}
	for (key, agent) in &before.agents {
		if registry
			.agents
			.get(key)
			.is_none_or(|new| new.id != agent.id)
		{
			agent_row(agent)?.remove(tx).await?;
		}
	}
	for (key, agent) in &registry.agents {
		if before.agents.get(key).is_none_or(|old| old.id != agent.id) {
			agent_row(agent)?.add(tx).await?;
		}
	}
	Ok(())
}
