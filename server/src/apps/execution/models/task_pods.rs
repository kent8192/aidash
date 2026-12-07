//! Tenant-owned Task placements, persistent layers and immutable base versions.
use chrono::{DateTime, Utc};
use reinhardt::{db::orm::Json, model};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "execution_space_base_versions")]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SpaceBaseVersion {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	#[field(field_type = "text")]
	pub digest: String,
	#[field]
	pub manifest_bytes: i64,
	#[field]
	pub is_current: bool,
	#[field]
	pub created_at: DateTime<Utc>,
}

#[model(app_label = "execution", table_name = "execution_space_base_blobs")]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SpaceBaseBlob {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	#[field]
	pub version_id: Uuid,
	#[field(field_type = "text")]
	pub digest: String,
}

#[model(app_label = "execution", table_name = "execution_task_layers")]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TaskLayer {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	#[field]
	pub task_id: Uuid,
	#[field]
	pub task_generation: i64,
	#[field]
	pub base_version_id: Uuid,
	#[field(null = true)]
	pub space_ancestor_id: Option<Uuid>,
	#[field(null = true)]
	pub result_version_id: Option<Uuid>,
	#[field(null = true)]
	pub result_parked: Option<bool>,
	#[field(null = true)]
	pub completion_sequence: Option<i64>,
	#[field(null = true)]
	pub retained_version_id: Option<Uuid>,
	#[field(null = true)]
	pub retained_bytes: Option<i64>,
	#[field(null = true)]
	pub last_stint_id: Option<Uuid>,
	#[field(null = true)]
	pub stint_notices: Option<Json<Value>>,
	#[field(null = true)]
	pub inherited_version_id: Option<Uuid>,
	#[field(null = true)]
	pub inherited_snapshot: Option<Json<Value>>,
	#[field(null = true)]
	pub patch_version_id: Option<Uuid>,
	#[field(null = true)]
	pub boot_patch: Option<Json<Value>>,
	#[field(null = true)]
	pub cleanup_receipt: Option<Json<Value>>,
	#[field(null = true)]
	pub pruned_generation: Option<i64>,
	#[field(null = true)]
	pub prune_retry_at: Option<DateTime<Utc>>,
	#[field]
	pub storage_bytes: i64,
	#[field(field_type = "text", null = true)]
	pub stint_delta: Option<String>,
	#[field]
	pub last_active_at: DateTime<Utc>,
	/// When the Layer's volume was deleted after its prune checkpoint was
	/// saved (#1384 decision 6). Its tree is then read from stored versions.
	#[field(null = true)]
	pub released_at: Option<DateTime<Utc>>,
}

#[model(app_label = "execution", table_name = "execution_task_pods")]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TaskPod {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	#[field(null = true)]
	pub layer_id: Option<Uuid>,
	#[field(null = true)]
	pub task_id: Option<Uuid>,
	#[field]
	pub generation: i64,
	#[field(field_type = "text")]
	pub state: String,
	#[field(field_type = "text")]
	pub image: String,
	#[field]
	pub cpu_millis: i32,
	#[field]
	pub memory_bytes: i64,
	#[field]
	pub storage_bytes: i64,
	#[field(null = true)]
	pub lease_expires_at: Option<DateTime<Utc>>,
	#[field]
	pub last_active_at: DateTime<Utc>,
}

#[model(app_label = "execution", table_name = "execution_layer_checkpoints")]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LayerCheckpoint {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	#[field]
	pub layer_id: Uuid,
	#[field]
	pub pod_id: Uuid,
	#[field]
	pub pod_generation: i64,
	#[field]
	pub task_generation: i64,
	#[field]
	pub ended_at: DateTime<Utc>,
	#[field]
	pub retry_at: DateTime<Utc>,
	#[field(field_type = "text")]
	pub state: String,
	#[field(field_type = "text", null = true)]
	pub digest: Option<String>,
}
