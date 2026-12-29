use super::*;
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "registry", table_name = "workspace_models")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceModels {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub provider: String,
	#[field(field_type = "text")]
	pub model: String,
	#[field(null = true)]
	pub connection_id: Option<Uuid>,
	#[field]
	pub uses_plan_connection: bool,
	#[field]
	pub definition: serde_json::Value,
	#[field]
	pub enabled: bool,
	#[field(null = true)]
	pub created_by: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(WorkspaceModels, id: field_id);
workspace_rows!(WorkspaceModels, field_workspace_id);

#[model(app_label = "registry", table_name = "workspace_skills")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSkills {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub version: String,
	#[field(field_type = "text")]
	pub description: String,
	#[field(field_type = "text")]
	pub instructions: String,
	#[field]
	pub files_manifest: serde_json::Value,
	#[field(field_type = "text")]
	pub sha256: String,
	#[field]
	pub enabled: bool,
	#[field]
	pub saved_by: Uuid,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(WorkspaceSkills, id: field_id);
workspace_rows!(WorkspaceSkills, field_workspace_id);

#[model(app_label = "registry", table_name = "script_tools")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptTools {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text")]
	pub version: String,
	#[field(field_type = "text")]
	pub language: String,
	#[field(field_type = "text")]
	pub source: String,
	#[field(field_type = "text")]
	pub sha256: String,
	#[field]
	pub input_schema: serde_json::Value,
	#[field]
	pub output_schema: serde_json::Value,
	#[field]
	pub effects: Vec<String>,
	#[field(field_type = "text")]
	pub replay: String,
	#[field]
	pub dependencies: serde_json::Value,
	#[field]
	pub tests: serde_json::Value,
	#[field]
	pub enabled: bool,
	#[field(null = true)]
	pub saved_by: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(ScriptTools, id: field_id);
workspace_rows!(ScriptTools, field_workspace_id);

#[model(app_label = "registry", table_name = "workspace_agents")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceAgents {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub agent_id: String,
	#[field(field_type = "text")]
	pub agent_version: String,
	#[field(null = true)]
	pub task_id: Option<Uuid>,
	#[field]
	pub definition: serde_json::Value,
	#[field(null = true)]
	pub created_by_run_id: Option<Uuid>,
	#[field(null = true)]
	pub saved_by: Option<Uuid>,
	#[field]
	pub created_at: DateTime<Utc>,
}
// W1D pins a version forever. This record intentionally has no update API.
impl WorkspaceAgents {
	pub async fn add(&self, tx: &mut AtomicTransaction) -> Result<()> {
		Self::objects().insert_with_executor(tx, self).await?;
		Ok(())
	}
}
workspace_rows!(WorkspaceAgents, field_workspace_id);

#[model(app_label = "registry", table_name = "plugins")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Plugins {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub name: String,
	#[field(field_type = "text", null = true)]
	pub version: Option<String>,
	#[field(field_type = "text")]
	pub source_kind: String,
	#[field(field_type = "text")]
	pub source_ref: String,
	#[field(null = true)]
	pub artifact_id: Option<Uuid>,
	#[field(null = true)]
	pub artifact_version: Option<i32>,
	#[field(field_type = "text")]
	pub package_sha256: String,
	#[field]
	pub manifest: serde_json::Value,
	#[field(null = true)]
	pub validation_report: Option<serde_json::Value>,
	#[field(null = true)]
	pub validated_at: Option<DateTime<Utc>>,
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
write_row!(Plugins, id: field_id);
workspace_rows!(Plugins, field_workspace_id);

#[model(app_label = "registry", table_name = "plugin_data")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginData {
	#[field(primary_key = true)]
	pub workspace_id: Uuid,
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
