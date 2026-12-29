//! A Plugin copy as a Workspace has it: whether a person saved and enabled it, and what the last
//! test of it showed (ADR 0286).
//!
//! Only a person enables a Plugin. A passed test, a met Goal and a Marketplace entry do not.
use super::{AgentPluginRef, CheckReport};
use crate::ids::{IdentityId, PluginId, WorkspaceId};
use crate::task::Actor;
use crate::text::refusals;
use crate::workspace::Access;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

refusals! {
	/// Why a Run does not get a Plugin or its data.
	pub enum PluginRefusal {
		NotEnabled => (
			"plugin_not_enabled", MaySucceed,
			"Nobody has enabled this Plugin in the Workspace. A person saves and enables it."
		),
		DataNotKept => (
			"plugin_data_not_kept", MaySucceed,
			"This Plugin keeps no data between Runs. A person can turn that on for it."
		),
		DataMoved { current: i64 } => (
			"plugin_data_moved", FailsAgain,
			"Another Run has saved data of this Plugin since. The saved version is {current}."
		),
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspacePlugin {
	pub id: PluginId,
	pub workspace_id: WorkspaceId,
	/// The pinned copy. A changed package is another copy with an id of its own.
	pub package: AgentPluginRef,
	/// The person who keeps it. An Agent can bring a package in for a test and no further.
	pub saved_by: Option<IdentityId>,
	pub enabled: bool,
	/// Whether it keeps data between Runs. Off until a person turns it on.
	pub keeps_data: bool,
	/// For people to read. Nothing depends on it.
	pub last_check: Option<CheckReport>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

impl WorkspacePlugin {
	/// Pin a copy in the Workspace, so it can be tested. No Run can use it yet.
	pub fn pin(
		id: PluginId,
		workspace: WorkspaceId,
		package: AgentPluginRef,
		by: Actor<'_>,
		now: DateTime<Utc>,
	) -> Result<Self> {
		by.within(workspace, now)?;
		package.validate()?;
		Ok(Self {
			id,
			workspace_id: workspace,
			package,
			saved_by: None,
			enabled: false,
			keeps_data: false,
			last_check: None,
			created_at: now,
			updated_at: now,
		})
	}

	/// Keep what a test of this copy showed. It changes nothing else.
	pub fn checked(&mut self, report: CheckReport) -> Result<()> {
		if report.digest != self.package.digest {
			return Err(Error::Invalid("the test was of another copy".into()));
		}
		self.updated_at = report.checked_at;
		self.last_check = Some(report);
		Ok(())
	}

	/// A person keeps the Plugin and lets Runs use it.
	pub fn save_and_enable(&mut self, by: Access, now: DateTime<Utc>) -> Result<()> {
		by.within(self.workspace_id)?;
		self.saved_by.get_or_insert(by.identity_id());
		self.enabled = true;
		self.updated_at = now;
		Ok(())
	}

	/// No Run that starts from now on gets it.
	pub fn disable(&mut self, by: Access, now: DateTime<Utc>) -> Result<()> {
		by.within(self.workspace_id)?;
		self.enabled = false;
		self.updated_at = now;
		Ok(())
	}

	pub fn keep_data(&mut self, by: Access, keep: bool, now: DateTime<Utc>) -> Result<()> {
		by.within(self.workspace_id)?;
		self.keeps_data = keep;
		self.updated_at = now;
		Ok(())
	}
}

/// The enabled copy that an Agent of `workspace` names. The Agent's own pin gives it no right to
/// the Plugin.
pub fn require_enabled<'a>(
	saved: &'a [WorkspacePlugin],
	workspace: WorkspaceId,
	wanted: &AgentPluginRef,
) -> std::result::Result<&'a WorkspacePlugin, PluginRefusal> {
	saved
		.iter()
		.find(|plugin| {
			plugin.workspace_id == workspace
				&& plugin.enabled
				&& plugin.saved_by.is_some()
				&& plugin.package == *wanted
		})
		.ok_or(PluginRefusal::NotEnabled)
}
