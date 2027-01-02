//! What a Plugin keeps between Runs, where an Administrator turned that on (ADR 0289).
//!
//! The Plugin is the Tenant's, its data is not: each Workspace has its own, for each Agent. While a
//! Run works, its data stays in its own Scratch Space. Saving is a step of its own: neither a
//! checkpoint of the Scratch Space nor its recovery publishes anything.
use super::stdio_session::{check_data, pack_data, unpack_data};
use super::{PluginFile, PluginRefusal, TenantPlugin};
use crate::ids::{PluginId, WorkspaceId};
use crate::task::Actor;
use crate::workspace::Workspace;
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

/// The saved version, one for each Workspace, Agent and Plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginData {
	pub workspace_id: WorkspaceId,
	pub agent_id: String,
	pub plugin_id: PluginId,
	/// Raised by each save, from 1.
	pub version: i64,
	pub payload: Vec<u8>,
	pub payload_sha256: String,
	pub updated_at: DateTime<Utc>,
}

/// A Plugin of the Tenant as one Agent uses it in one Workspace.
#[derive(Debug, Clone, Copy)]
pub struct PluginUse<'a> {
	plugin: &'a TenantPlugin,
	workspace_id: WorkspaceId,
	agent_id: &'a str,
}

impl<'a> PluginUse<'a> {
	pub fn of(plugin: &'a TenantPlugin, workspace: &Workspace, agent_id: &'a str) -> Result<Self> {
		if plugin.tenant_id != workspace.tenant_id {
			return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
		}
		Ok(Self {
			plugin,
			workspace_id: workspace.id,
			agent_id,
		})
	}
}

impl PluginData {
	/// Replace the saved version by `files`.
	///
	/// `current` is what is stored for this Workspace, Agent and Plugin, and `expected` the version
	/// the writer started from, 0 where there was none. If someone has saved since, nothing is
	/// written and the writer learns which version is there.
	pub fn save(
		current: Option<&Self>,
		place: PluginUse<'_>,
		by: Actor<'_>,
		expected: i64,
		files: &[PluginFile],
		now: DateTime<Utc>,
	) -> Result<Self> {
		let PluginUse {
			plugin,
			workspace_id,
			agent_id,
		} = place;
		match by {
			Actor::Person(access) => access.within(workspace_id)?,
			Actor::Run(run, authority) => {
				run.admits_work_on(workspace_id, run.task_id, authority, now)?;
				if run.agent_id != agent_id {
					return Err(Error::Invalid("the data belongs to another Agent".into()));
				}
			}
		}
		if !plugin.enabled {
			return Err(PluginRefusal::NotEnabled.into());
		}
		if !plugin.keeps_data {
			return Err(PluginRefusal::DataNotKept.into());
		}
		if current.is_some_and(|saved| {
			saved.workspace_id != workspace_id
				|| saved.plugin_id != plugin.id
				|| saved.agent_id != agent_id
		}) {
			return Err(Error::Invalid(
				"the saved data belongs to another Workspace, Agent or Plugin".into(),
			));
		}
		let version = current.map_or(0, |saved| saved.version);
		if version != expected {
			return Err(PluginRefusal::DataMoved { current: version }.into());
		}
		check_data(
			files
				.iter()
				.map(|file| (file.path.as_str(), file.bytes.len() as u64)),
			false,
		)
		.map_err(|why| Error::Invalid(why.into()))?;
		let payload = pack_data(files);
		Ok(Self {
			workspace_id,
			agent_id: agent_id.to_owned(),
			plugin_id: plugin.id,
			version: version
				.checked_add(1)
				.ok_or_else(|| Error::Conflict("Plugin data version exhausted".into()))?,
			payload_sha256: format!("sha256:{:x}", Sha256::digest(&payload)),
			payload,
			updated_at: now,
		})
	}

	/// The files a Run starts from, or `None` when the stored bytes are damaged.
	pub fn files(&self) -> Option<Vec<PluginFile>> {
		if self.payload_sha256 != format!("sha256:{:x}", Sha256::digest(&self.payload)) {
			return None;
		}
		unpack_data(&self.payload)
	}
}
