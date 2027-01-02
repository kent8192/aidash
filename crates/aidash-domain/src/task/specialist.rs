//! An Agent that a Run made for one problem of its Task (ADR 0283).
//!
//! It works with what the Task has already. It brings no access, no allowance and no Slot of its
//! own, and it is gone with the Task unless an Administrator saves it in the Tenant Registry.
use super::{AgentRef, RunAuthority, Task, TaskRun};
use crate::agent_engine::AgentEngine;
use crate::custom_image::ImageChoice;
use crate::ids::{ConnectionId, RunId, TaskId, WorkspaceId};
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
		EngineOutside => (
			"engine_outside_task", FailsAgain,
			"The Task's Agents do not run on this engine, so its specialist cannot either."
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

/// Official base image variants offered by the Deployment. Custom images are selected
/// via [`ImageChoice::Custom`] and verified through Workspace digest approvals (ADR 0295).
#[derive(
	Debug,
	Clone,
	Copy,
	Default,
	PartialEq,
	Eq,
	PartialOrd,
	Ord,
	Hash,
	Serialize,
	Deserialize,
	JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum BaseImage {
	#[default]
	Base,
	Office,
	Browser,
	DataScience,
}

/// What an Agent works with besides its engine, by the exact version each is pinned to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct WorkingSet {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub base_image: Option<ImageChoice>,
	pub skills: BTreeSet<String>,
	pub plugins: BTreeSet<String>,
	pub connections: BTreeSet<ConnectionId>,
}

/// What the Agents of a Task can already use, all of them together.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TaskResources {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub base_image: Option<ImageChoice>,
	pub engines: BTreeSet<AgentEngine>,
	pub uses: WorkingSet,
}

impl TaskResources {
	/// Add what one of the Agents brings that the Requester started the Task with.
	pub fn add(&mut self, engine: AgentEngine, uses: WorkingSet) {
		self.engines.insert(engine);
		self.uses.skills.extend(uses.skills);
		self.uses.plugins.extend(uses.plugins);
		self.uses.connections.extend(uses.connections);
	}

	fn cover(&self, wanted: &NewSpecialist) -> std::result::Result<(), SpecialistRefusal> {
		if !self.engines.contains(&wanted.engine) {
			return Err(SpecialistRefusal::EngineOutside);
		}
		if !wanted.uses.skills.is_subset(&self.uses.skills) {
			return Err(SpecialistRefusal::SkillOutside);
		}
		if !wanted.uses.plugins.is_subset(&self.uses.plugins) {
			return Err(SpecialistRefusal::PluginOutside);
		}
		if !wanted.uses.connections.is_subset(&self.uses.connections) {
			return Err(SpecialistRefusal::ConnectionOutside);
		}
		Ok(())
	}
}

/// An Agent as its definition describes it, on either engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSpecialist {
	pub agent: AgentRef,
	pub name: String,
	pub instructions: String,
	pub engine: AgentEngine,
	pub uses: WorkingSet,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Specialist {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub agent: AgentRef,
	pub name: String,
	pub instructions: String,
	pub engine: AgentEngine,
	pub uses: WorkingSet,
	pub created_by_run_id: RunId,
	pub created_at: DateTime<Utc>,
}

impl Specialist {
	/// It joins the Task like any other help, by [`HelpRequest::admit`](super::help::HelpRequest).
	pub fn create(
		task: &Task,
		creator: &TaskRun,
		authority: &RunAuthority,
		available: &TaskResources,
		new: NewSpecialist,
		now: DateTime<Utc>,
	) -> Result<Self> {
		task.require_active()?;
		creator.admits_work_on(task.workspace_id, task.id, authority, now)?;
		available.cover(&new)?;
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
			engine: new.engine,
			uses: new.uses,
			created_by_run_id: creator.id,
			created_at: now,
		})
	}

	/// Whether `task` may start a Run of it. Another Task needs the Agent that was saved from it.
	pub fn is_available_to(&self, task: &Task) -> bool {
		self.workspace_id == task.workspace_id && self.task_id == task.id
	}

	/// The definition for the Tenant Registry, which outlives the Task and serves every Workspace
	/// of the Tenant. It says what the Task was about, so whoever saves it can read the Task as
	/// well.
	pub fn save(&self, by: Access) -> Result<NewSpecialist> {
		by.require_administrator(self.workspace_id)?;
		Ok(NewSpecialist {
			agent: self.agent.clone(),
			name: self.name.clone(),
			instructions: self.instructions.clone(),
			engine: self.engine.clone(),
			uses: self.uses.clone(),
		})
	}
}
