//! A Tenant's execution settings (#1009).
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "identity", table_name = "tenant_execution_settings")]
#[derive(Serialize, Deserialize)]
pub struct TenantExecutionSettings {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	/// Consecutive Lease Recoveries before a Crash Loop Failure, 1 to 20.
	#[field]
	pub lease_recovery_limit: i32,
	#[field(default = 365)]
	pub archived_thread_retention_days: i32,
	/// The Tenant rounds ceiling for bounded and unbounded Back Passes,
	/// 1 to 1000, 32 by default (ADR 0193).
	#[field(default = 32)]
	pub topology_max_rounds: i32,
	#[field(null = true)]
	pub disabled_preinstalled_tools: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	#[field(null = true)]
	pub task_pod: Option<reinhardt::db::orm::Json<serde_json::Value>>,
	#[field]
	pub revision: i64,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field(field_type = "text")]
	pub updated_by: String,
	#[field(field_type = "text", null = true)]
	pub journal_archive: Option<String>,
	#[field(null = true)]
	pub journal_archive_days: Option<i32>,
}
