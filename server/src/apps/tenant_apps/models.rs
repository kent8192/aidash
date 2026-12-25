//! Reinhardt ORM models for Tenant Apps persistence (#1658).
//!
//! Field definitions match `workspaces/0159_tenant_apps.rs`,
//! `workspaces/0161_tenant_apps_state.rs` and `workspaces/0162_app_trials.rs`.
use chrono::{DateTime, Utc};
use reinhardt::db::orm::Json;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Active Serving Version and pod hint state for one Tenant App in a Tenant.
#[model(app_label = "workspaces", table_name = "app_serving_versions")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppServingVersionRow {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true, field_type = "text")]
	pub app_id: String,
	#[field(field_type = "text")]
	pub source: String,
	#[field(null = true)]
	pub version_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub version: Option<String>,
	#[field(field_type = "text", null = true)]
	pub previous_version: Option<String>,
	#[field(field_type = "text", null = true)]
	pub selected_by: Option<String>,
	#[field(null = true)]
	pub selected_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub withdrawn_reason: Option<String>,
	#[field(null = true)]
	pub withdrawn_at: Option<DateTime<Utc>>,
	#[field]
	pub always_on: bool,
	#[field(field_type = "text")]
	pub pod_status: String,
	#[field]
	pub updated_at: DateTime<Utc>,
}

/// One placed instance of a Tenant App in a Node or across a Tenant.
#[model(app_label = "workspaces", table_name = "app_placements")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppPlacementRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub app_id: String,
	#[field(field_type = "text")]
	pub source: String,
	#[field(field_type = "text")]
	pub scope: String,
	#[field(field_type = "text", null = true)]
	pub node: Option<String>,
	#[field(null = true)]
	pub allowed_nodes: Option<Json<Value>>,
	#[field(field_type = "text")]
	pub name: String,
	#[field]
	pub settings: Json<Value>,
	#[field(null = true)]
	pub viewer_restriction: Option<Json<Value>>,
	#[field]
	pub revision: i64,
	#[field(field_type = "text")]
	pub created_by: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(field_type = "text")]
	pub updated_by: String,
	#[field]
	pub updated_at: DateTime<Utc>,
}

/// Immutable append-only audit entry for a Placement creation, update, or removal.
#[model(app_label = "workspaces", table_name = "app_placement_changes")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppPlacementChangeRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub placement_id: Uuid,
	#[field(field_type = "text")]
	pub app_id: String,
	#[field(field_type = "text")]
	pub action: String,
	#[field(field_type = "text")]
	pub actor: String,
	#[field]
	pub changed_at: DateTime<Utc>,
	#[field(field_type = "text")]
	pub summary: String,
	#[field]
	pub settings_changed: bool,
	#[field]
	pub restriction_changed: bool,
	#[field(null = true)]
	pub before_spec: Option<Json<Value>>,
	#[field(null = true)]
	pub after_spec: Option<Json<Value>>,
}

/// Per-subject rail pin for an App Placement.
#[model(app_label = "workspaces", table_name = "app_pins")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppPinRow {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true, field_type = "text")]
	pub subject: String,
	#[field(primary_key = true)]
	pub placement_id: Uuid,
	#[field]
	pub pinned_at: DateTime<Utc>,
}

/// Per-subject recent open timestamp driving 7-day App Pod pre-warming.
#[model(app_label = "workspaces", table_name = "app_recent_opens")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppRecentOpenRow {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true, field_type = "text")]
	pub subject: String,
	#[field(primary_key = true)]
	pub placement_id: Uuid,
	#[field(field_type = "text")]
	pub app_id: String,
	#[field]
	pub last_opened_at: DateTime<Utc>,
}

/// One person's trial of a Tenant App version that is not in service.
#[model(app_label = "workspaces", table_name = "app_trials")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppTrialRow {
	/// Also the `placement_id` of its Preview origin.
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub subject: String,
	#[field(field_type = "text")]
	pub app_id: String,
	#[field(field_type = "text")]
	pub version: String,
	/// The `PlacementSpec` the version is shown with.
	#[field]
	pub spec: Json<Value>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
