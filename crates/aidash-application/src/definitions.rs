//! Workspace model, Skill and saved Agent versions. Task-local Specialists
//! become reusable only through the explicit save operation.
use crate::{Error, Result, coordination::WorkspaceState};
use aidash_domain::{
	ForbiddenReason, WorkspaceId,
	ids::{ConnectionId, IdentityId, RunId},
	model::ModelConfig,
	plan_connections::Scope,
	registry::{Entry, rules},
	task::{AgentRef, specialist::NewSpecialist},
};
use chrono::{DateTime, Utc};
use uuid::Uuid;

#[derive(Clone)]
pub struct WorkspaceModel {
	pub id: Uuid,
	pub workspace_id: WorkspaceId,
	pub name: String,
	pub connection_id: Option<ConnectionId>,
	pub definition: ModelConfig,
	pub enabled: bool,
	pub created_by: Option<IdentityId>,
	pub created_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct WorkspaceSkill {
	pub id: Uuid,
	pub workspace_id: WorkspaceId,
	pub definition: Entry,
	pub sha256: String,
	pub enabled: bool,
	pub saved_by: IdentityId,
	pub created_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct SavedAgent {
	pub id: Uuid,
	pub workspace_id: WorkspaceId,
	pub definition: NewSpecialist,
	pub created_by_run_id: Option<RunId>,
	pub saved_by: IdentityId,
	pub created_at: DateTime<Utc>,
}

impl WorkspaceState {
	pub(crate) fn require_connection(&self, id: ConnectionId) -> Result<()> {
		self.connections
			.iter()
			.find(|c| {
				c.workspace_id == self.workspace.id
					&& c.connection_id == id
					&& c.revoked_at.is_none()
			})
			.map(|_| ())
			.ok_or_else(|| Error::NotFound("Workspace Connection".into()))
	}

	pub fn register_model(
		&mut self,
		person: IdentityId,
		name: String,
		definition: ModelConfig,
		connection: Option<ConnectionId>,
		now: DateTime<Utc>,
	) -> Result<WorkspaceModel> {
		self.access(person)?;
		if name.trim().is_empty()
			|| definition.model_id.trim().is_empty()
			|| definition.provider_credential.is_some() != connection.is_some()
		{
			return Err(Error::Invalid(
				"A model requires a name and the matching payer".into(),
			));
		}
		if definition.uses_plan_connection() {
			Scope::of(&self.workspace, person)
				.map_err(|_| Error::ForbiddenBecause(ForbiddenReason::WrongScope))?;
		}
		if let Some(id) = connection {
			self.require_connection(id)?
		}
		definition.validate_provider_grant()?;
		definition.validate_plan_usage()?;
		definition.validate_provider_route()?;
		definition.validate_wire_api()?;
		definition.validate_model_variant()?;
		definition.validate_model_family()?;
		definition.validate_cache_mode()?;
		definition.validate_compaction_threshold()?;
		if self.models.contains_key(&name) {
			return Err(Error::Conflict("Model already exists".into()));
		}
		let model = WorkspaceModel {
			id: Uuid::new_v4(),
			workspace_id: self.workspace.id,
			name: name.clone(),
			connection_id: connection,
			definition,
			enabled: true,
			created_by: Some(person),
			created_at: now,
		};
		self.models.insert(name, model.clone());
		Ok(model)
	}

	pub fn save_skill(
		&mut self,
		person: IdentityId,
		definition: Entry,
		now: DateTime<Utc>,
	) -> Result<WorkspaceSkill> {
		self.access(person)?;
		if definition.kind != "skill" {
			return Err(Error::Invalid("Expected a Skill".into()));
		}
		rules::validate_metadata(&definition, true)?;
		rules::validate_skill(&definition)?;
		let key = format!("{}@{}", definition.id, definition.version);
		if self.skills.contains_key(&key) {
			return Err(Error::Conflict("Skill version already exists".into()));
		}
		let saved = WorkspaceSkill {
			id: Uuid::new_v4(),
			workspace_id: self.workspace.id,
			sha256: rules::digest(&definition.config),
			definition,
			enabled: true,
			saved_by: person,
			created_at: now,
		};
		self.skills.insert(key, saved.clone());
		Ok(saved)
	}

	pub fn register_agent(
		&mut self,
		person: IdentityId,
		definition: NewSpecialist,
		now: DateTime<Utc>,
	) -> Result<AgentRef> {
		self.access(person)?;
		let pin = &definition.agent;
		if pin.agent_id.trim().is_empty()
			|| pin.agent_id == "goal-judge"
			|| pin.agent_version.trim().is_empty()
			|| pin.agent_version == "latest"
			|| definition.name.trim().is_empty()
			|| definition.instructions.trim().is_empty()
		{
			return Err(Error::Invalid(
				"An Agent needs a pinned version, name and instructions".into(),
			));
		}
		if self.agents.contains_key(pin)
			|| self.tasks.values().any(|s| s.specialists.contains_key(pin))
		{
			return Err(Error::Conflict("Agent version already exists".into()));
		}
		let uses = &definition.uses;
		if uses.models.iter().any(|name| {
			self.models
				.get(name)
				.is_none_or(|m| !m.enabled || m.workspace_id != self.workspace.id)
		}) || uses.skills.iter().any(|key| {
			self.skills
				.get(key)
				.is_none_or(|s| !s.enabled || s.workspace_id != self.workspace.id)
		}) {
			return Err(Error::NotFound("Agent model or Skill".into()));
		}
		for &connection in &uses.connections {
			self.require_connection(connection)?;
		}
		let pin = pin.clone();
		self.agents.insert(
			pin.clone(),
			SavedAgent {
				id: Uuid::new_v4(),
				workspace_id: self.workspace.id,
				definition,
				created_by_run_id: None,
				saved_by: person,
				created_at: now,
			},
		);
		Ok(pin)
	}
}
