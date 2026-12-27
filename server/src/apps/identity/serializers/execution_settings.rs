//! A Tenant's execution settings (#1009).
use aidash_domain::scratch::execution_pod::{
	EffectivePodCapacity, PodCapacityOverride, PodCapacityPolicy,
};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A preinstalled tool a Tenant Administrator may disable or re-enable.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PreinstalledTool {
	pub id: String,
	pub name: String,
	pub description: String,
}

/// A Tenant that never stored settings reads the defaults at revision 0.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TenantExecutionSettings {
	/// Consecutive Lease Recoveries before a Crash Loop Failure: 1 to 20, 5 by
	/// default.
	pub lease_recovery_limit: u32,
	pub archived_thread_retention_days: u32,
	pub journal_archive: aidash_domain::context::lifecycle::ArchiveMode,
	pub journal_archive_days: u32,
	/// The Tenant rounds ceiling for bounded and unbounded Back Passes.
	/// It defaults to 32 until a person changes it.
	pub topology_max_rounds: u32,
	pub task_pod: EffectivePodCapacity,
	pub task_pod_override: PodCapacityOverride,
	/// Deployment minimum bounds on Task Pod overrides (null fields use built-in limits).
	#[serde(default)]
	pub task_pod_minimum: PodCapacityOverride,
	/// Deployment maximum bounds on Task Pod overrides (`adaptive_storage: false`
	/// disallows enabling adaptive Task Layer storage).
	#[serde(default)]
	pub task_pod_maximum: PodCapacityOverride,
	/// Preinstalled tool IDs disabled across this Tenant, including pinned versions.
	#[serde(default)]
	pub disabled_preinstalled_tools: Vec<String>,
	/// Preinstalled tools available to toggle in this Deployment.
	#[serde(default)]
	pub preinstalled_tools: Vec<PreinstalledTool>,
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
	pub journal_archive: Option<aidash_domain::context::lifecycle::ArchiveMode>,
	pub journal_archive_days: Option<u32>,
	/// Omit to keep the stored ceiling. The Conductor never writes this.
	#[serde(default)]
	pub topology_max_rounds: Option<u32>,
	/// Replace the Tenant capacity override. If any reservation field is
	/// supplied, also replace the reservation override. Use nulls to reset it.
	#[schemars(with = "Option<PodCapacityOverride>")]
	pub task_pod: Option<TaskPodOverrideUpdate>,
	/// Omit to retain the current list. Supply an empty list to enable all tools.
	pub disabled_preinstalled_tools: Option<Vec<String>>,
	pub expected_revision: i64,
}

#[derive(Debug)]
pub struct TaskPodOverrideUpdate {
	values: PodCapacityOverride,
	replaces_reservation: bool,
}

impl<'de> Deserialize<'de> for TaskPodOverrideUpdate {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let value = serde_json::Value::deserialize(deserializer)?;
		let replaces_reservation = [
			"start_cpu_millis",
			"floor_cpu_millis",
			"start_memory_bytes",
			"floor_memory_bytes",
		]
		.iter()
		.any(|field| value.get(*field).is_some());
		let values = serde_json::from_value(value).map_err(serde::de::Error::custom)?;
		Ok(Self {
			values,
			replaces_reservation,
		})
	}
}

impl TaskPodOverrideUpdate {
	pub(crate) fn apply(self, previous: PodCapacityOverride) -> PodCapacityOverride {
		let mut values = self.values;
		if !self.replaces_reservation {
			values.start_cpu_millis = previous.start_cpu_millis;
			values.floor_cpu_millis = previous.floor_cpu_millis;
			values.start_memory_bytes = previous.start_memory_bytes;
			values.floor_memory_bytes = previous.floor_memory_bytes;
		}
		values
	}
}

impl TenantExecutionSettings {
	pub(crate) fn from_stored(
		stored: crate::apps::identity::repositories::execution_settings::Stored,
		limits: aidash_domain::capacity::CapacityLimits,
		file: &aidash_domain::capacity::DeploymentCapacity,
		policy: &PodCapacityPolicy,
		preinstalled_tools: Vec<PreinstalledTool>,
	) -> Self {
		Self {
			lease_recovery_limit: stored.lease_recovery_limit,
			task_pod: policy.describe(&stored.task_pod),
			task_pod_override: stored.task_pod,
			task_pod_minimum: policy.minimum.clone(),
			task_pod_maximum: policy.maximum.clone(),
			completion_attachment_files: limits
				.completion_attachment_files
				.unwrap_or(file.completion_attachment_files),
			completion_attachment_bytes: limits
				.completion_attachment_bytes
				.unwrap_or(file.completion_attachment_bytes),
			revision: stored.revision,
			archived_thread_retention_days: stored.archived_thread_retention_days,
			journal_archive: stored.journal_archive,
			journal_archive_days: stored.journal_archive_days,
			topology_max_rounds: stored.topology_max_rounds,
			disabled_preinstalled_tools: stored.disabled_preinstalled_tools,
			preinstalled_tools,
			updated_at: stored.updated_at,
			updated_by: stored.updated_by,
		}
	}
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoalJudgeModel {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub investigation: Option<aidash_domain::goal::investigation::Settings>,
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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn task_pod_override_update_applies_storage_fields_and_preserves_unspecified_reservation() {
		let previous = PodCapacityOverride {
			start_cpu_millis: Some(300),
			floor_cpu_millis: Some(150),
			start_storage_bytes: Some(4 << 30),
			floor_storage_bytes: Some(1 << 30),
			adaptive_storage: Some(false),
			..Default::default()
		};
		let update: TaskPodOverrideUpdate = serde_json::from_value(serde_json::json!({
			"storage_bytes": 10_u64 << 30,
			"start_storage_bytes": 3_u64 << 30,
			"adaptive_storage": true
		}))
		.unwrap();
		let applied = update.apply(previous);
		assert_eq!(applied.storage_bytes, Some(10 << 30));
		assert_eq!(applied.start_storage_bytes, Some(3 << 30));
		assert_eq!(applied.floor_storage_bytes, None);
		assert_eq!(applied.adaptive_storage, Some(true));
		// CPU/memory reservation stays preserved when omitted.
		assert_eq!(applied.start_cpu_millis, Some(300));
		assert_eq!(applied.floor_cpu_millis, Some(150));
	}
}
