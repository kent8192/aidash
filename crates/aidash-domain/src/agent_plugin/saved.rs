//! A Plugin copy in the Tenant Registry: whether an Administrator saved and enabled it, and what
//! the last test of it showed (ADR 0289).
//!
//! An Administrator enables a Plugin. A passed test, a met Goal and a Marketplace entry do not.
use super::{AgentPluginRef, CheckReport, PluginSource, PromotedArtifact};
use crate::ids::{IdentityId, PluginId, TenantId};
use crate::tenant::TenantAccess;
use crate::text::refusals;
use crate::{Error, ForbiddenReason, Result};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

refusals! {
	/// Why a Run does not get a Plugin or its data.
	pub enum PluginRefusal {
		NotEnabled => (
			"plugin_not_enabled", MaySucceed,
			"Nobody has enabled this Plugin in the Tenant Registry. An Administrator saves and enables it."
		),
		DataNotKept => (
			"plugin_data_not_kept", MaySucceed,
			"This Plugin keeps no data between Runs. An Administrator can turn that on for it."
		),
		DataMoved { current: i64 } => (
			"plugin_data_moved", FailsAgain,
			"Another Run has saved data of this Plugin since. The saved version is {current}."
		),
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TenantPlugin {
	pub id: PluginId,
	pub tenant_id: TenantId,
	/// The pinned copy. A changed package is another copy with an id of its own.
	pub package: AgentPluginRef,
	/// Who keeps it. Until then it is there to be tested.
	pub saved_by: Option<IdentityId>,
	pub enabled: bool,
	/// Whether it keeps data between Runs. Off until an Administrator turns it on.
	pub keeps_data: bool,
	/// For people to read. Nothing depends on it.
	pub last_check: Option<CheckReport>,
	pub created_at: DateTime<Utc>,
	pub updated_at: DateTime<Utc>,
}

impl TenantPlugin {
	/// Pin a public package in the Tenant Registry, so that it can be tested. No Run can use it
	/// yet.
	///
	/// An Artifact is not public: see [`promote`](Self::promote).
	pub fn pin(
		id: PluginId,
		by: TenantAccess,
		package: AgentPluginRef,
		now: DateTime<Utc>,
	) -> Result<Self> {
		if matches!(package.source, PluginSource::Artifact { .. }) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted));
		}
		Self::unsaved(id, by, package, now)
	}

	/// Pin a package that an Agent made in one of the Tenant's Workspaces.
	pub fn promote(
		id: PluginId,
		by: TenantAccess,
		artifact: PromotedArtifact,
		now: DateTime<Utc>,
	) -> Result<Self> {
		Self::unsaved(id, by, artifact.into_package(by.tenant_id())?, now)
	}

	fn unsaved(
		id: PluginId,
		by: TenantAccess,
		package: AgentPluginRef,
		now: DateTime<Utc>,
	) -> Result<Self> {
		by.require_administrator(by.tenant_id())?;
		package.validate()?;
		Ok(Self {
			id,
			tenant_id: by.tenant_id(),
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

	/// Keep the Plugin and let Runs use it.
	pub fn save_and_enable(&mut self, by: TenantAccess, now: DateTime<Utc>) -> Result<()> {
		by.require_administrator(self.tenant_id)?;
		self.saved_by.get_or_insert(by.identity_id());
		self.enabled = true;
		self.updated_at = now;
		Ok(())
	}

	/// No Run that starts from now on gets it.
	pub fn disable(&mut self, by: TenantAccess, now: DateTime<Utc>) -> Result<()> {
		by.require_administrator(self.tenant_id)?;
		self.enabled = false;
		self.updated_at = now;
		Ok(())
	}

	pub fn keep_data(&mut self, by: TenantAccess, keep: bool, now: DateTime<Utc>) -> Result<()> {
		by.require_administrator(self.tenant_id)?;
		self.keeps_data = keep;
		self.updated_at = now;
		Ok(())
	}
}

/// The enabled copy that an Agent of `tenant` names. The Agent's own pin gives it no right to the
/// Plugin.
pub fn require_enabled<'a>(
	saved: &'a [TenantPlugin],
	tenant: TenantId,
	wanted: &AgentPluginRef,
) -> std::result::Result<&'a TenantPlugin, PluginRefusal> {
	saved
		.iter()
		.find(|plugin| {
			plugin.tenant_id == tenant
				&& plugin.enabled
				&& plugin.saved_by.is_some()
				&& plugin.package == *wanted
		})
		.ok_or(PluginRefusal::NotEnabled)
}
