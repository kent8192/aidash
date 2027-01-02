use super::*;
use chrono::{DateTime, Utc};
use reinhardt::model;
use serde::{Deserialize, Serialize};

#[model(app_label = "knowledge", table_name = "memory_notes")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemoryNotes {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub title: String,
	#[field(field_type = "text")]
	pub body: String,
	#[field]
	pub tags: Vec<String>,
	#[field]
	pub revision: i64,
	#[field(null = true)]
	pub deleted_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub source_item_kind: Option<String>,
	#[field(null = true)]
	pub source_item_id: Option<Uuid>,
	#[field(null = true)]
	pub source_item_version: Option<i32>,
	#[field(field_type = "text")]
	pub updated_by_kind: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
}
write_row!(MemoryNotes, id: field_id);
workspace_rows!(MemoryNotes, field_workspace_id);

#[model(app_label = "knowledge", table_name = "collections")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Collections {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field(field_type = "text")]
	pub slug: String,
	#[field(field_type = "text")]
	pub label: String,
	#[field(null = true)]
	pub retention_days: Option<i32>,
	#[field(field_type = "text")]
	pub created_by: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field(field_type = "text", null = true)]
	pub deleted_by: Option<String>,
	#[field(null = true)]
	pub deleted_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub purge_after: Option<DateTime<Utc>>,
}
write_row!(Collections, id: field_id);
workspace_rows!(Collections, field_workspace_id);

#[model(app_label = "knowledge", table_name = "collection_rules")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollectionRules {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub collection_id: Uuid,
	#[field(field_type = "text")]
	pub field_path: String,
	#[field(field_type = "text")]
	pub kind: String,
	#[field(field_type = "text", null = true)]
	pub value_type: Option<String>,
	#[field(null = true)]
	pub target_collection_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub created_by: String,
	#[field]
	pub created_at: DateTime<Utc>,
}
write_row!(CollectionRules, id: field_id);
workspace_rows!(CollectionRules, field_workspace_id);

#[model(app_label = "knowledge", table_name = "collection_records")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollectionRecords {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub collection_id: Uuid,
	#[field]
	pub version: i64,
	#[field]
	pub data: serde_json::Value,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field(null = true)]
	pub deleted_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub purge_after: Option<DateTime<Utc>>,
}
write_row!(CollectionRecords, id: field_id);
workspace_rows!(CollectionRecords, field_workspace_id);

#[model(app_label = "knowledge", table_name = "collection_record_versions")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollectionRecordVersions {
	#[field(primary_key = true)]
	pub record_id: Uuid,
	#[field(primary_key = true)]
	pub version: i64,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub collection_id: Uuid,
	#[field(field_type = "text")]
	pub change_kind: String,
	#[field]
	pub data: serde_json::Value,
	#[field]
	pub changed_fields: serde_json::Value,
	#[field]
	pub evidence: serde_json::Value,
	#[field(field_type = "text")]
	pub changed_by: String,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(null = true)]
	pub script_call_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub request_key: Option<String>,
	#[field(field_type = "text", null = true)]
	pub request_sha256: Option<String>,
	#[field]
	pub changed_at: DateTime<Utc>,
}
write_row!(CollectionRecordVersions, record_id: field_record_id, version: field_version);
workspace_rows!(CollectionRecordVersions, field_workspace_id);

#[model(app_label = "knowledge", table_name = "collection_unique_values")]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CollectionUniqueValues {
	#[field(primary_key = true)]
	pub rule_id: Uuid,
	#[field(primary_key = true)]
	pub record_id: Uuid,
	#[field]
	pub workspace_id: Uuid,
	#[field]
	pub collection_id: Uuid,
	#[field(field_type = "text")]
	pub normalized_value: String,
}
write_row!(CollectionUniqueValues, rule_id: field_rule_id, record_id: field_record_id);
workspace_rows!(CollectionUniqueValues, field_workspace_id);
