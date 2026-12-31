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
