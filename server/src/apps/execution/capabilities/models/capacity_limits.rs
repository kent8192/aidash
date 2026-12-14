//! Capacity limits Deployment Administrators set (ADR 0146 amendment, #1168
//! decisions 1, 2 and 4). Unset columns leave a limit unset.
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};

/// The row of the whole Deployment has an empty `tenant`; every other row is
/// one Tenant's override. A Tenant's own value comes first, then the
/// Deployment's; unset means no limit.
#[model(app_label = "execution", table_name = "core_capacity_limits")]
#[derive(Serialize, Deserialize)]
pub struct CoreCapacityLimits {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(null = true)]
	pub retained_bytes: Option<i64>,
	#[field(null = true)]
	pub scratch_capacity_bytes: Option<i64>,
	#[field(null = true)]
	pub completion_attachment_files: Option<i64>,
	#[field(null = true)]
	pub completion_attachment_bytes: Option<i64>,
	#[field]
	pub revision: i64,
	#[field(auto_now_add = true)]
	pub updated_at: DateTime<Utc>,
}

/// The `tenant` of the Deployment's row.
pub const DEPLOYMENT_ROW: &str = "";
