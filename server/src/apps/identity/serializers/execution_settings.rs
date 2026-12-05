//! A Tenant's execution settings (#1009).
use aidash_domain::scratch::execution_pod::{
	EffectivePodCapacity, PodCapacityOverride, PodCapacityPolicy,
};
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
	pub task_pod: EffectivePodCapacity,
	pub task_pod_override: PodCapacityOverride,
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
	/// Replace the Tenant override. An empty object uses the Deployment settings.
	pub task_pod: Option<PodCapacityOverride>,
	pub expected_revision: i64,
}

impl TenantExecutionSettings {
	pub(crate) fn from_stored(
		stored: crate::apps::identity::repositories::execution_settings::Stored,
		limits: aidash_domain::capacity::CapacityLimits,
		file: &aidash_domain::capacity::DeploymentCapacity,
		policy: &PodCapacityPolicy,
	) -> Self {
		Self {
			lease_recovery_limit: stored.lease_recovery_limit,
			task_pod: policy.describe(&stored.task_pod),
			task_pod_override: stored.task_pod,
			completion_attachment_files: limits
				.completion_attachment_files
				.unwrap_or(file.completion_attachment_files),
			completion_attachment_bytes: limits
				.completion_attachment_bytes
				.unwrap_or(file.completion_attachment_bytes),
			revision: stored.revision,
			archived_thread_retention_days: stored.archived_thread_retention_days,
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
