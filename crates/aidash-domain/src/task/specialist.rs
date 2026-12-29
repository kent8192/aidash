//! An Agent that a Run made for one problem of its Task (ADR 0280).
//!
//! It works with what the Task has already. It brings no access, no allowance and no Slot of its
//! own, and it is gone with the Task unless a person saves it.
use super::{AgentRef, RunAuthority, Task, TaskRun};
use crate::ids::{ConnectionId, IdentityId, RunId, TaskId, WorkspaceId};
use crate::text::refusals;
use crate::workspace::Access;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

const MAX_INSTRUCTIONS_BYTES: usize = 32 * 1024;
const MAX_NAME_CHARS: usize = 100;

refusals! {
	/// Why a Run may not have the Agent it described.
	pub enum SpecialistRefusal {
		ModelOutside => (
			"model_outside_task", FailsAgain,
			"The Task's Agents do not use this model, so its specialist cannot either."
		),
		SkillOutside => (
			"skill_outside_task", FailsAgain,
			"The Task's Agents do not have this Skill, so its specialist cannot either."
		),
		PluginOutside => (
			"plugin_outside_task", FailsAgain,
			"The Task's Agents do not have this Plugin, so its specialist cannot either."
		),
		ConnectionOutside => (
			"connection_outside_task", FailsAgain,
			"The Task's Agents do not use this Connection, so its specialist cannot either."
		),
	}
}

/// What the Agents of a Task can already use, by the exact version each is pinned to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WorkingSet {
	pub models: BTreeSet<String>,
	pub skills: BTreeSet<String>,
	pub plugins: BTreeSet<String>,
	pub connections: BTreeSet<ConnectionId>,
}

impl WorkingSet {
	/// The set of a Task is the union over the Agents its Requester started it with.
	pub fn join(mut self, other: Self) -> Self {
		self.models.extend(other.models);
		self.skills.extend(other.skills);
		self.plugins.extend(other.plugins);
		self.connections.extend(other.connections);
		self
	}

	fn covers(&self, wanted: &Self) -> std::result::Result<(), SpecialistRefusal> {
		if !wanted.models.is_subset(&self.models) {
			return Err(SpecialistRefusal::ModelOutside);
		}
		if !wanted.skills.is_subset(&self.skills) {
			return Err(SpecialistRefusal::SkillOutside);
		}
		if !wanted.plugins.is_subset(&self.plugins) {
			return Err(SpecialistRefusal::PluginOutside);
		}
		if !wanted.connections.is_subset(&self.connections) {
			return Err(SpecialistRefusal::ConnectionOutside);
		}
		Ok(())
	}
}

/// What a Run asks for.
#[derive(Debug, Clone)]
pub struct NewSpecialist {
	pub agent: AgentRef,
	pub name: String,
	pub instructions: String,
	pub uses: WorkingSet,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Specialist {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub agent: AgentRef,
	pub name: String,
	pub instructions: String,
	pub uses: WorkingSet,
	pub created_by_run_id: RunId,
	pub created_at: DateTime<Utc>,
	/// The person who kept it for later Tasks, if someone did.
	pub saved_by: Option<IdentityId>,
}

impl Specialist {
	/// It joins the Task like any other help, by [`HelpRequest::admit`](super::help::HelpRequest).
	pub fn create(
		task: &Task,
		creator: &TaskRun,
		authority: &RunAuthority,
		available: &WorkingSet,
		new: NewSpecialist,
		now: DateTime<Utc>,
	) -> Result<Self> {
		task.require_active()?;
		creator.admits_work_on(task.workspace_id, task.id, authority, now)?;
		available.covers(&new.uses)?;
		let name = new.name.trim();
		if name.is_empty()
			|| name.chars().count() > MAX_NAME_CHARS
			|| new.instructions.trim().is_empty()
			|| new.instructions.len() > MAX_INSTRUCTIONS_BYTES
		{
			return Err(Error::Invalid(
				"a specialist has a name of 1 to 100 characters and instructions of 1 to 32768 \
				 bytes"
					.into(),
			));
		}
		Ok(Self {
			workspace_id: task.workspace_id,
			task_id: task.id,
			agent: new.agent,
			name: name.to_owned(),
			instructions: new.instructions,
			uses: new.uses,
			created_by_run_id: creator.id,
			created_at: now,
			saved_by: None,
		})
	}

	/// Whether `task` may start a Run of it.
	pub fn is_available_to(&self, task: &Task) -> bool {
		self.workspace_id == task.workspace_id
			&& (self.task_id == task.id || self.saved_by.is_some())
	}

	/// Keep the definition beyond its Task. Only a person does.
	pub fn save(&mut self, by: Access) -> Result<()> {
		by.within(self.workspace_id)?;
		self.saved_by.get_or_insert(by.identity_id());
		Ok(())
	}
}
