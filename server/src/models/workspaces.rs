use super::*;
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "workspaces", table_name = "tenants")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tenants {
	#[field]
	pub registry_proposals: serde_json::Value,
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub slug: String,
	#[field(field_type = "text")]
	pub label: String,
	#[field(field_type = "text")]
	pub kind: String,
	#[field]
	pub owner_identity_id: Uuid,
	#[field]
	pub mcp_clients_enabled: bool,
	#[field]
	pub separate_image_approver: bool,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(Tenants, id: field_id);
tenant_rows!(Tenants, field_id);

#[model(app_label = "workspaces", table_name = "tenant_members")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantMembers {
	#[field(primary_key = true)]
	pub tenant_id: Uuid,
	#[field(primary_key = true)]
	pub identity_id: Uuid,
	#[field(field_type = "text")]
	pub role: String,
	#[field]
	pub joined_at: DateTime<Utc>,
}
write_row!(TenantMembers, tenant_id: field_tenant_id, identity_id: field_identity_id);
tenant_rows!(TenantMembers, field_tenant_id);

#[model(app_label = "workspaces", table_name = "tenant_invitations")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantInvitations {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field]
	pub token_hash: Vec<u8>,
	#[field(field_type = "text")]
	pub role: String,
	#[field]
	pub workspace_ids: serde_json::Value,
	#[field]
	pub invited_by: Uuid,
	#[field]
	pub history_disclosure_accepted: bool,
	#[field]
	pub expires_at: DateTime<Utc>,
	#[field(null = true)]
	pub accepted_by: Option<Uuid>,
	#[field(null = true)]
	pub accepted_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub revoked_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(TenantInvitations, id: field_id);
tenant_rows!(TenantInvitations, field_tenant_id);

#[model(app_label = "workspaces", table_name = "workspaces")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Workspaces {
	#[field]
	pub discovery_policy: serde_json::Value,
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub slug: String,
	#[field(field_type = "text")]
	pub label: String,
	#[field(field_type = "text")]
	pub access_mode: String,
	#[field]
	pub created_by: Uuid,
	#[field]
	pub dreaming_enabled: bool,
	#[field]
	pub network: serde_json::Value,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(Workspaces, id: field_id);
workspace_rows!(Workspaces, field_id);

#[model(app_label = "workspaces", table_name = "workspace_members")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceMembers {
	#[field(primary_key = true)]
	pub workspace_id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(primary_key = true)]
	pub identity_id: Uuid,
	#[field]
	pub added_by: Uuid,
	#[field]
	pub history_disclosure_accepted: bool,
	#[field]
	pub admin_self_join: bool,
	#[field]
	pub joined_at: DateTime<Utc>,
}
write_row!(WorkspaceMembers, workspace_id: field_workspace_id, identity_id: field_identity_id);
workspace_rows!(WorkspaceMembers, field_workspace_id);

#[model(app_label = "workspaces", table_name = "uploads")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Uploads {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub created_by: Uuid,
	#[field(field_type = "text")]
	pub file_name: String,
	#[field(field_type = "text")]
	pub media_type: String,
	#[field]
	pub total_bytes: i64,
	#[field]
	pub received_bytes: i64,
	#[field(field_type = "text")]
	pub storage_key: String,
	#[field]
	pub parts: serde_json::Value,
	#[field(field_type = "text", null = true)]
	pub sha256: Option<String>,
	#[field(null = true)]
	pub writer: Option<Uuid>,
	#[field(null = true)]
	pub writer_expires_at: Option<DateTime<Utc>>,
	#[field]
	pub expires_at: DateTime<Utc>,
	#[field(null = true)]
	pub completed_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(Uploads, id: field_id);
workspace_rows!(Uploads, field_workspace_id);

#[model(app_label = "workspaces", table_name = "workspace_files")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceFiles {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(primary_key = true)]
	pub version: i32,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub path: String,
	#[field(field_type = "text")]
	pub sha256: String,
	#[field]
	pub size_bytes: i64,
	#[field(field_type = "text")]
	pub media_type: String,
	#[field(field_type = "text")]
	pub storage_key: String,
	#[field]
	pub created_by: Uuid,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub deleted_at: Option<DateTime<Utc>>,
}
write_row!(WorkspaceFiles, id: field_id, version: field_version);
workspace_rows!(WorkspaceFiles, field_workspace_id);

#[model(app_label = "workspaces", table_name = "duties")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Duties {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(null = true)]
	pub requester_identity_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub title: String,
	#[field(field_type = "text")]
	pub goal: String,
	#[field]
	pub input: serde_json::Value,
	#[field(field_type = "text")]
	pub trigger_kind: String,
	#[field]
	pub trigger_config: serde_json::Value,
	#[field(field_type = "text", null = true)]
	pub webhook_secret_version: Option<String>,
	#[field(null = true)]
	pub connection_id: Option<Uuid>,
	#[field(null = true)]
	pub poll_script_tool_id: Option<Uuid>,
	#[field(null = true)]
	pub filter_script_tool_id: Option<Uuid>,
	#[field]
	pub coalesce_by_key: bool,
	#[field]
	pub initial_participants: i32,
	#[field(field_type = "text")]
	pub status: String,
	#[field(field_type = "text", null = true)]
	pub stop_reason: Option<String>,
	#[field(null = true)]
	pub next_due_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub drafted_by_run_id: Option<Uuid>,
	#[field(null = true)]
	pub enabled_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub stopped_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(Duties, id: field_id);
workspace_rows!(Duties, field_workspace_id);

#[model(app_label = "workspaces", table_name = "duty_advance_consents")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DutyAdvanceConsents {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field]
	pub duty_id: Uuid,
	#[field]
	pub granted_by: Uuid,
	#[field]
	pub connection_id: Uuid,
	#[field(field_type = "text")]
	pub destination: String,
	#[field(field_type = "text")]
	pub operation: String,
	#[field(field_type = "text")]
	pub target: String,
	#[field]
	pub expires_at: DateTime<Utc>,
	#[field(null = true)]
	pub revoked_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(DutyAdvanceConsents, id: field_id);
workspace_rows!(DutyAdvanceConsents, field_workspace_id);

#[model(app_label = "workspaces", table_name = "duty_events")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DutyEvents {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub duty_id: Uuid,
	#[field(field_type = "text")]
	pub external_event_key: String,
	#[field(field_type = "text", null = true)]
	pub coalesce_key: Option<String>,
	#[field]
	pub payload: serde_json::Value,
	#[field(field_type = "text")]
	pub outcome: String,
	#[field(field_type = "text", null = true)]
	pub reason: Option<String>,
	#[field(null = true)]
	pub delivered_run_id: Option<Uuid>,
	#[field(null = true)]
	pub superseded_by_id: Option<Uuid>,
	#[field]
	pub attempts: i32,
	#[field]
	pub next_attempt_at: DateTime<Utc>,
	#[field]
	pub received_at: DateTime<Utc>,
	#[field(null = true)]
	pub processed_at: Option<DateTime<Utc>>,
}
write_row!(DutyEvents, id: field_id);
workspace_rows!(DutyEvents, field_workspace_id);
