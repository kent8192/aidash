//! A Tenant's execution settings (#1009).
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A Tenant that never stored settings reads the defaults at revision 0.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TenantExecutionSettings {
	/// Consecutive Lease Recoveries before a Crash Loop Failure: 1 to 20, 5 by
	/// default.
	pub lease_recovery_limit: u32,
	pub archived_thread_retention_days: u32,
	/// Preinstalled tool IDs disabled across this Tenant, including pinned versions.
	#[serde(default)]
	pub disabled_preinstalled_tools: Vec<String>,
	/// Effective maximum files per Completion Message.
	pub completion_attachment_files: u64,
	/// Effective maximum total bytes per Completion Message.
	pub completion_attachment_bytes: u64,
	pub revision: i64,
	pub updated_at: Option<DateTime<Utc>>,
	pub updated_by: Option<String>,
}

/// Replaces the settings when `expected_revision` is still current (409
/// otherwise).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TenantExecutionSettingsUpdate {
	pub lease_recovery_limit: u32,
	pub archived_thread_retention_days: Option<u32>,
	/// Omit to retain the current list. Supply an empty list to enable all tools.
	pub disabled_preinstalled_tools: Option<Vec<String>>,
	pub expected_revision: i64,
}

impl TenantExecutionSettings {
	pub(crate) fn from_stored(
		stored: crate::apps::identity::repositories::execution_settings::Stored,
		limits: aidash_domain::capacity::CapacityLimits,
		file: &aidash_domain::capacity::DeploymentCapacity,
	) -> Self {
		Self {
			lease_recovery_limit: stored.lease_recovery_limit,
			completion_attachment_files: limits
				.completion_attachment_files
				.unwrap_or(file.completion_attachment_files),
			completion_attachment_bytes: limits
				.completion_attachment_bytes
				.unwrap_or(file.completion_attachment_bytes),
			revision: stored.revision,
			archived_thread_retention_days: stored.archived_thread_retention_days,
			disabled_preinstalled_tools: stored.disabled_preinstalled_tools,
			updated_at: stored.updated_at,
			updated_by: stored.updated_by,
		}
	}
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoalJudgeModel {
	pub model: Option<aidash_domain::registry::EntityRef>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConductorModel {
	pub task_model: Option<aidash_domain::TaskModel>,
}

/// The settings page picks the model and Node. The host owns the team.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfiguratorThread {
	pub request: String,
	pub task_model: Option<aidash_domain::TaskModel>,
	pub node: Option<aidash_domain::nodes::NodeName>,
}
