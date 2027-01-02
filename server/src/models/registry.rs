use super::*;
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "registry", table_name = "tenant_models")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantModels {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field(null = true)]
	pub connection_id: Option<Uuid>,
	#[field]
	pub definition: serde_json::Value,
	#[field]
	pub enabled: bool,
	#[field(null = true)]
	pub created_by: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(TenantModels, id: field_id);
tenant_rows!(TenantModels, field_tenant_id);

#[model(app_label = "registry", table_name = "tenant_skills")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantSkills {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub skill_id: String,
	#[field(field_type = "text")]
	pub version: String,
	#[field]
	pub definition: serde_json::Value,
	#[field(field_type = "text")]
	pub sha256: String,
	#[field]
	pub enabled: bool,
	#[field]
	pub saved_by: Uuid,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(TenantSkills, id: field_id);
tenant_rows!(TenantSkills, field_tenant_id);

#[model(app_label = "registry", table_name = "tenant_script_tools")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantScriptTools {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub version: String,
	#[field(field_type = "text")]
	pub description: String,
	#[field]
	pub definition: serde_json::Value,
	#[field(field_type = "text")]
	pub source_code: String,
	#[field(field_type = "text")]
	pub sha256: String,
	#[field]
	pub enabled: bool,
	#[field]
	pub created_by: Uuid,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(TenantScriptTools, id: field_id);
tenant_rows!(TenantScriptTools, field_tenant_id);

// A pinned version never changes. A definition that nothing uses can still be removed.
#[model(app_label = "registry", table_name = "tenant_agents")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantAgents {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub agent_id: String,
	#[field(field_type = "text")]
	pub agent_version: String,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub description: String,
	#[field]
	pub engine: serde_json::Value,
	#[field]
	pub definition: serde_json::Value,
	#[field]
	pub saved_by: Uuid,
	#[field(null = true)]
	pub created_by_run_id: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(TenantAgents, id: field_id);
tenant_rows!(TenantAgents, field_tenant_id);

#[model(app_label = "registry", table_name = "tenant_plugins")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantPlugins {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub version: String,
	#[field]
	pub source: serde_json::Value,
	#[field(field_type = "text")]
	pub digest: String,
	#[field(field_type = "text", null = true)]
	pub package_blob_key: Option<String>,
	#[field]
	pub manifest: serde_json::Value,
	#[field(null = true)]
	pub check_report: Option<serde_json::Value>,
	#[field]
	pub enabled: bool,
	#[field]
	pub keeps_data: bool,
	#[field(null = true)]
	pub saved_by: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(TenantPlugins, id: field_id);
tenant_rows!(TenantPlugins, field_tenant_id);

#[model(app_label = "registry", table_name = "plugin_data")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginData {
	#[field(primary_key = true)]
	pub workspace_id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub agent_id: String,
	#[field(primary_key = true)]
	pub plugin_id: Uuid,
	#[field]
	pub version: i64,
	#[field]
	pub payload: Vec<u8>,
	#[field(field_type = "text")]
	pub payload_sha256: String,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(PluginData, workspace_id: field_workspace_id, agent_id: field_agent_id, plugin_id: field_plugin_id);
workspace_rows!(PluginData, field_workspace_id);

#[model(app_label = "registry", table_name = "configurator_sessions")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfiguratorSessions {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub title: String,
	#[field]
	pub created_by: Uuid,
	#[field]
	pub approved_payers: serde_json::Value,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(ConfiguratorSessions, id: field_id);
tenant_rows!(ConfiguratorSessions, field_tenant_id);

#[model(app_label = "registry", table_name = "configurator_messages")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfiguratorMessages {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field]
	pub session_id: Uuid,
	#[field]
	pub sequence: i64,
	#[field(field_type = "text")]
	pub author_kind: String,
	#[field(null = true)]
	pub author_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub body: String,
	#[field]
	pub tool_calls: serde_json::Value,
	#[field]
	pub diffs: serde_json::Value,
	#[field]
	pub action_cards: serde_json::Value,
	#[field(null = true)]
	pub ended_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub engine: Option<String>,
	#[field(field_type = "text", null = true)]
	pub payer: Option<String>,
	#[field(null = true)]
	pub spent_nanocredits: Option<i64>,
	#[field(null = true)]
	pub unknown_cost_calls: Option<i64>,
	#[field(null = true)]
	pub included_calls: Option<i64>,
	#[field(null = true)]
	pub input_tokens: Option<i64>,
	#[field(null = true)]
	pub output_tokens: Option<i64>,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(ConfiguratorMessages, id: field_id);
tenant_rows!(ConfiguratorMessages, field_tenant_id);

#[model(app_label = "registry", table_name = "configurator_models")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfiguratorModels {
	#[field(primary_key = true)]
	pub tenant_id: Uuid,
	#[field(null = true)]
	pub tenant_model_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub deployment_label: Option<String>,
	#[field(field_type = "text", null = true)]
	pub deployment_provider: Option<String>,
	#[field(field_type = "text", null = true)]
	pub deployment_model: Option<String>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(ConfiguratorModels, tenant_id: field_tenant_id);
tenant_rows!(ConfiguratorModels, field_tenant_id);

#[model(app_label = "registry", table_name = "deployment_dependency_policy")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeploymentDependencyPolicy {
	#[field(primary_key = true)]
	pub singleton: i32,
	#[field]
	pub policy: serde_json::Value,
	#[field]
	pub revision: i64,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(DeploymentDependencyPolicy, singleton: field_singleton);

#[model(app_label = "registry", table_name = "image_withdrawals")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImageWithdrawals {
	#[field(primary_key = true, field_type = "text")]
	pub digest: String,
	#[field(field_type = "text")]
	pub kind: String,
	#[field(field_type = "text")]
	pub reason: String,
	#[field(null = true)]
	pub grace_until: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub successor_digest: Option<String>,
	#[field(field_type = "text")]
	pub withdrawn_by: String,
	#[field]
	pub withdrawn_at: DateTime<Utc>,
	#[field(null = true)]
	pub reinstated_at: Option<DateTime<Utc>>,
}
write_row!(ImageWithdrawals, digest: field_digest);

#[model(app_label = "registry", table_name = "public_image_inspections")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublicImageInspections {
	#[field(primary_key = true, field_type = "text")]
	pub digest: String,
	#[field(field_type = "text", null = true)]
	pub advisories_version: Option<String>,
	#[field(field_type = "text", null = true)]
	pub rules_version: Option<String>,
	#[field(field_type = "text")]
	pub scan_verdict: String,
	#[field]
	pub evidence: serde_json::Value,
	#[field]
	pub sbom_keys: serde_json::Value,
	#[field(null = true)]
	pub matched_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub scanned_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub claimed_until: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(PublicImageInspections, digest: field_digest);

#[model(app_label = "registry", table_name = "tenant_dependency_policies")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantDependencyPolicies {
	#[field(primary_key = true)]
	pub tenant_id: Uuid,
	#[field]
	pub policy: serde_json::Value,
	#[field]
	pub revision: i64,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(TenantDependencyPolicies, tenant_id: field_tenant_id);
tenant_rows!(TenantDependencyPolicies, field_tenant_id);

#[model(app_label = "registry", table_name = "tenant_dependency_exceptions")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantDependencyExceptions {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field]
	pub rule: serde_json::Value,
	#[field]
	pub scope: serde_json::Value,
	#[field(field_type = "text")]
	pub reason: String,
	#[field]
	pub approved_by: serde_json::Value,
	#[field]
	pub approved_at: DateTime<Utc>,
	#[field]
	pub expires_at: DateTime<Utc>,
	#[field(null = true)]
	pub revoked_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub revoked_by: Option<serde_json::Value>,
}
write_row!(TenantDependencyExceptions, id: field_id);
tenant_rows!(TenantDependencyExceptions, field_tenant_id);

#[model(app_label = "registry", table_name = "tenant_images")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantImages {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field]
	pub source: serde_json::Value,
	#[field(field_type = "text", null = true)]
	pub digest: Option<String>,
	#[field(field_type = "text", null = true)]
	pub stored_reference: Option<String>,
	#[field]
	pub platforms: serde_json::Value,
	#[field]
	pub size_bytes: i64,
	#[field]
	pub is_public: bool,
	#[field(field_type = "text")]
	pub status: String,
	#[field(field_type = "text", null = true)]
	pub status_detail: Option<String>,
	#[field(null = true)]
	pub decision: Option<serde_json::Value>,
	#[field(null = true)]
	pub evaluated_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub withdrawal: Option<serde_json::Value>,
	#[field]
	pub approve_for: serde_json::Value,
	#[field]
	pub registered_by: Uuid,
	#[field]
	pub import_attempts: i32,
	#[field(null = true)]
	pub import_lease_until: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub import_next_attempt_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub last_used_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub removed_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub bytes_deleted_at: Option<DateTime<Utc>>,
}
write_row!(TenantImages, id: field_id);
tenant_rows!(TenantImages, field_tenant_id);

#[model(app_label = "registry", table_name = "workspace_image_approvals")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceImageApprovals {
	#[field(primary_key = true)]
	pub workspace_id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(primary_key = true)]
	pub image_id: Uuid,
	#[field(field_type = "text")]
	pub digest: String,
	#[field]
	pub approved_by: Uuid,
	#[field]
	pub acknowledged: serde_json::Value,
	#[field]
	pub approved_at: DateTime<Utc>,
	#[field(null = true)]
	pub withdrawn_at: Option<DateTime<Utc>>,
}
write_row!(WorkspaceImageApprovals, workspace_id: field_workspace_id, image_id: field_image_id);
workspace_rows!(WorkspaceImageApprovals, field_workspace_id);

#[model(app_label = "registry", table_name = "dependency_evidence")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DependencyEvidence {
	#[field(primary_key = true)]
	pub tenant_id: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub subject: String,
	#[field(primary_key = true, field_type = "text")]
	pub sha256: String,
	#[field]
	pub evidence: serde_json::Value,
	#[field(field_type = "text")]
	pub decision: String,
	#[field]
	pub findings: serde_json::Value,
	#[field(field_type = "text")]
	pub policy_sha256: String,
	#[field]
	pub evaluated_at: DateTime<Utc>,
	#[field]
	pub valid_until: DateTime<Utc>,
	#[field(null = true)]
	pub claimed_until: Option<DateTime<Utc>>,
}
write_row!(DependencyEvidence, tenant_id: field_tenant_id, subject: field_subject, sha256: field_sha256);
tenant_rows!(DependencyEvidence, field_tenant_id);

#[model(app_label = "registry", table_name = "tenant_image_inspections")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantImageInspections {
	#[field(primary_key = true)]
	pub tenant_id: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub digest: String,
	#[field(field_type = "text", null = true)]
	pub advisories_version: Option<String>,
	#[field(field_type = "text", null = true)]
	pub rules_version: Option<String>,
	#[field(field_type = "text")]
	pub scan_verdict: String,
	#[field]
	pub evidence: serde_json::Value,
	#[field]
	pub sbom_keys: serde_json::Value,
	#[field(null = true)]
	pub matched_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub scanned_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub claimed_until: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(TenantImageInspections, tenant_id: field_tenant_id, digest: field_digest);
tenant_rows!(TenantImageInspections, field_tenant_id);

#[model(app_label = "registry", table_name = "tenant_image_decisions")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantImageDecisions {
	#[field(primary_key = true)]
	pub tenant_id: Uuid,
	#[field(primary_key = true)]
	pub image_id: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub digest: String,
	#[field(field_type = "text")]
	pub decision: String,
	#[field]
	pub findings: serde_json::Value,
	#[field]
	pub high_ids: serde_json::Value,
	#[field(field_type = "text")]
	pub policy_sha256: String,
	#[field]
	pub evaluated_at: DateTime<Utc>,
	#[field]
	pub valid_until: DateTime<Utc>,
}
write_row!(TenantImageDecisions, tenant_id: field_tenant_id, image_id: field_image_id, digest: field_digest);
tenant_rows!(TenantImageDecisions, field_tenant_id);

#[model(app_label = "registry", table_name = "tenant_inspection_usage")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantInspectionUsage {
	#[field(primary_key = true)]
	pub tenant_id: Uuid,
	#[field(primary_key = true, field_type = "text")]
	pub month: String,
	#[field]
	pub registrations: i32,
	#[field]
	pub bytes: i64,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(TenantInspectionUsage, tenant_id: field_tenant_id, month: field_month);
tenant_rows!(TenantInspectionUsage, field_tenant_id);

#[model(app_label = "registry", table_name = "tenant_audit_events")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantAuditEvents {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub tenant_id: Uuid,
	#[field(null = true)]
	pub about_workspace_id: Option<Uuid>,
	#[field]
	pub actor: serde_json::Value,
	#[field(field_type = "text")]
	pub action: String,
	#[field]
	pub target: serde_json::Value,
	#[field]
	pub details: serde_json::Value,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(TenantAuditEvents, id: field_id);
tenant_rows!(TenantAuditEvents, field_tenant_id);
