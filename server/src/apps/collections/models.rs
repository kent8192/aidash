//! Reinhardt ORM models for versioned collections (#1655).
//!
//! Field definitions match `workspaces/0147_collections.rs` and
//! `workspaces/0149_collections_state.rs`.
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::{db::orm::Json, model};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// A versioned collection owned by a single `(tenant, node)`.
#[model(app_label = "workspaces", table_name = "collections")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CollectionRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field(field_type = "text")]
	pub name: String,
	#[field(null = true)]
	pub retention_days: Option<i32>,
	#[field(field_type = "text")]
	pub created_by: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(null = true)]
	pub deleted_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub deleted_by: Option<String>,
	#[field(null = true)]
	pub purge_after: Option<DateTime<Utc>>,
}

/// An integrity rule attached to a field path of a collection.
#[model(app_label = "workspaces", table_name = "collection_rules")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CollectionRuleRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "node"],
		db_constraint = "collection_rules_collection_fkey",
		db_index = false,
		on_delete = NoAction,
		on_update = NoAction
	)]
	pub collection: ForeignKeyField<CollectionRow>,
	#[field(field_type = "text")]
	pub field_path: String,
	#[field(field_type = "text")]
	pub kind: String,
	#[field(field_type = "text", null = true)]
	pub value_type: Option<String>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "node"],
		db_constraint = "collection_rules_target_fkey",
		db_index = false,
		null = true,
		on_delete = NoAction,
		on_update = NoAction
	)]
	pub target_collection: ForeignKeyField<CollectionRow>,
	#[field(field_type = "text")]
	pub created_by: String,
	#[field]
	pub created_at: DateTime<Utc>,
}

/// Current state of a structured JSON record in a collection.
#[model(app_label = "workspaces", table_name = "collection_records")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "node"],
		db_constraint = "collection_records_collection_fkey",
		db_index = false,
		on_delete = NoAction,
		on_update = NoAction
	)]
	pub collection: ForeignKeyField<CollectionRow>,
	#[field]
	pub version: i64,
	#[field]
	pub data: Json<Value>,
	#[field]
	pub payload_bytes: i64,
	#[field(field_type = "text")]
	pub created_by: String,
	#[field]
	pub created_at: DateTime<Utc>,
	#[field(field_type = "text")]
	pub updated_by: String,
	#[field]
	pub updated_at: DateTime<Utc>,
	#[field(null = true)]
	pub deleted_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub deleted_by: Option<String>,
	#[field(null = true)]
	pub purge_after: Option<DateTime<Utc>>,
}

/// Immutable snapshot created on every record mutation.
#[model(app_label = "workspaces", table_name = "collection_record_versions")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordVersionRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "node"],
		db_constraint = "collection_record_versions_collection_fkey",
		db_index = false,
		on_delete = NoAction,
		on_update = NoAction
	)]
	pub collection: ForeignKeyField<CollectionRow>,
	#[field]
	pub record_id: Uuid,
	#[field]
	pub version: i64,
	#[field(field_type = "text")]
	pub change_kind: String,
	#[field]
	pub data: Json<Value>,
	#[field]
	pub payload_bytes: i64,
	#[field]
	pub changed_fields: Json<Value>,
	#[field(field_type = "text")]
	pub changed_by: String,
	#[field]
	pub changed_at: DateTime<Utc>,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(null = true)]
	pub app_version_id: Option<Uuid>,
	#[field(field_type = "text", null = true)]
	pub script_tool_version: Option<String>,
	#[field(null = true)]
	pub cause_event_id: Option<Uuid>,
	#[field]
	pub evidence: Json<Value>,
	/// The digest of the whole request that wrote this version under an
	/// idempotency key.
	#[field(field_type = "text", null = true)]
	pub write_digest: Option<String>,
}

/// A request an app or a script made under an idempotency key, for requests
/// whose effect leaves no trace that outlives them (#1657).
#[model(app_label = "workspaces", table_name = "app_request_keys")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppRequestKeyRow {
	/// Follows from the caller, the kind of request, its target and the key.
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field(field_type = "text")]
	pub request_digest: String,
	/// What a repeat needs to be answered like the first request.
	#[field(null = true)]
	pub result: Option<Json<Value>>,
	#[field]
	pub created_at: DateTime<Utc>,
}

/// Canonicalized values enforcing `unique` rules across live records.
#[model(app_label = "workspaces", table_name = "collection_unique_values")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UniqueValueRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "node"],
		db_constraint = "collection_unique_values_collection_fkey",
		db_index = false,
		on_delete = NoAction,
		on_update = NoAction
	)]
	pub collection: ForeignKeyField<CollectionRow>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "node"],
		db_constraint = "collection_unique_values_rule_fkey",
		db_index = false,
		on_delete = NoAction,
		on_update = NoAction
	)]
	pub rule: ForeignKeyField<CollectionRuleRow>,
	#[field]
	pub record_id: Uuid,
	#[field(field_type = "text")]
	pub normalized_value: String,
}
