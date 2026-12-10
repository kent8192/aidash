//! Deployment Administrators' capacity limits (#1168 decisions 1, 2 and 4).
use serde::{Deserialize, Serialize};

/// `PUT /api/capacity-limits/deployment` and
/// `PUT /api/capacity-limits/tenants/{tenant}`. An omitted or null limit is
/// unset: for the Deployment that is no limit, for a Tenant it follows the
/// Deployment.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, reinhardt::Validate)]
#[serde(deny_unknown_fields)]
pub struct CapacityLimitsInput {
	/// Tenant storage, in bytes.
	#[serde(default)]
	pub retained_bytes: Option<u64>,
	/// The largest Scratch Space capacity a Tenant may set, in bytes.
	#[serde(default)]
	pub scratch_capacity_bytes: Option<u64>,
	#[serde(default)]
	pub completion_attachment_files: Option<u64>,
	#[serde(default)]
	pub completion_attachment_bytes: Option<u64>,
	/// The revision this change was made against; 0 when there is no row yet.
	pub expected_revision: i64,
}

/// One row: the Deployment's (`tenant` absent) or a Tenant's override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CapacityLimitsRow {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tenant: Option<String>,
	pub retained_bytes: Option<u64>,
	pub scratch_capacity_bytes: Option<u64>,
	pub completion_attachment_files: Option<u64>,
	pub completion_attachment_bytes: Option<u64>,
	/// 0 while nothing is stored.
	pub revision: i64,
}

/// `GET /api/capacity-limits`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CapacityLimitsList {
	pub deployment: CapacityLimitsRow,
	pub tenants: Vec<CapacityLimitsRow>,
	/// `[deployment] scratch_capacity_bytes`, used when no row sets a Scratch
	/// Space ceiling.
	pub file_scratch_capacity_bytes: Option<u64>,
	pub file_completion_attachment_files: u64,
	pub file_completion_attachment_bytes: u64,
}

/// `DELETE /api/capacity-limits/tenants/{tenant}`: the Tenant follows the
/// Deployment's limits again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CapacityLimitsRemoved {
	pub removed: bool,
}

/// A Deployment Administrator's view of one open dependency outage.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct OutageRow {
	pub id: String,
	pub tenant: String,
	pub kind: String,
	pub reason: String,
	/// Who the representative asked for help, when it did.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub asked: Option<String>,
	pub since: chrono::DateTime<chrono::Utc>,
	pub next_try: chrono::DateTime<chrono::Utc>,
	pub representative: uuid::Uuid,
	pub waiting: usize,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AllocationHealth {
	pub scratch_space_id: String,
	pub pod_uid: Option<String>,
	pub cause: Option<String>,
	pub asked: Option<String>,
	pub detail: Option<String>,
	pub memory_bytes: Option<u64>,
	pub memory_limit: Option<u64>,
	pub threads: Option<u64>,
	pub process_limit: Option<u64>,
	pub commands: Option<u64>,
}
