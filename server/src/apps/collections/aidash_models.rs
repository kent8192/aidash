//! Reinhardt ORM models for App API Aidash data tables (#1866).
//!
//! Field definitions match `workspaces/0150_app_aidash_data.rs` and
//! `workspaces/0152_app_aidash_data_state.rs`.
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A notice delivered by `notify` to the acting person's bell (#1866 d13).
#[model(app_label = "workspaces", table_name = "app_notifications")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppNotificationRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub recipient: String,
	#[field(field_type = "text", null = true)]
	pub node: Option<String>,
	#[field(field_type = "text")]
	pub title: String,
	#[field(field_type = "text")]
	pub body: String,
	#[field(field_type = "text", null = true)]
	pub link: Option<String>,
	#[field(field_type = "text")]
	pub source_kind: String,
	#[field(null = true)]
	pub app_version_id: Option<Uuid>,
	#[field(null = true)]
	pub placement_id: Option<Uuid>,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(null = true)]
	pub duty_id: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub read_at: Option<DateTime<Utc>>,
}

/// An Aidash data read recorded as a Read dependency of a Run (#1866 d14).
#[model(app_label = "workspaces", table_name = "app_run_reads")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppRunReadRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "app_run_reads_run_fkey",
		db_index = false,
		on_delete = NoAction,
		on_update = NoAction
	)]
	pub run: ForeignKeyField<crate::apps::execution::models::Run>,
	#[field(field_type = "text", null = true)]
	pub node: Option<String>,
	#[field(field_type = "text")]
	pub kind: String,
	#[field(field_type = "text")]
	pub source: String,
	#[field]
	pub created_at: DateTime<Utc>,
}

/// Read Coalescing audit row for App API reads; denials are always recorded (#1866 d15).
#[model(app_label = "workspaces", table_name = "app_read_audit")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppReadAuditRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub policy_revision: i64,
	#[field(field_type = "text")]
	pub viewer: String,
	#[field(null = true)]
	pub app_version_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub kind: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field]
	pub allowed: bool,
	#[field(field_type = "text", null = true)]
	pub reason: Option<String>,
	#[field]
	pub created_at: DateTime<Utc>,
}
