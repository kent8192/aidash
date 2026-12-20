//! Tenant-owned Task placements, persistent layers and immutable base versions.
use chrono::{DateTime, Utc};
use reinhardt::db::associations::ForeignKeyField;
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
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "execution_space_base_versions_space_fk",
		db_index = false,
		on_delete = Cascade
	)]
	pub scratch_space: ForeignKeyField<crate::apps::workspaces::models::ScratchSpace>,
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
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "scratch_space_id"],
		db_constraint = "execution_space_base_blobs_version_fk",
		db_index = false,
		on_delete = Cascade
	)]
	pub version: ForeignKeyField<SpaceBaseVersion>,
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
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "scratch_space_id"],
		db_constraint = "execution_task_layers_base_fk",
		db_index = false
	)]
	pub base_version: ForeignKeyField<SpaceBaseVersion>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "scratch_space_id"],
		db_constraint = "task_layer_space_ancestor_fk",
		db_index = false,
		null = true
	)]
	pub space_ancestor: ForeignKeyField<SpaceBaseVersion>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "scratch_space_id"],
		db_constraint = "task_layer_result_version_fk",
		db_index = false,
		null = true
	)]
	pub result_version: ForeignKeyField<SpaceBaseVersion>,
	#[field(null = true)]
	pub result_parked: Option<bool>,
	#[field(null = true)]
	pub completion_sequence: Option<i64>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "scratch_space_id"],
		db_constraint = "task_layer_retained_version_fk",
		db_index = false,
		null = true
	)]
	pub retained_version: ForeignKeyField<SpaceBaseVersion>,
	#[field(null = true)]
	pub retained_bytes: Option<i64>,
	#[field(null = true)]
	pub last_stint_id: Option<Uuid>,
	#[field(null = true)]
	pub stint_notices: Option<Json<Value>>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "scratch_space_id"],
		db_constraint = "task_layer_inherited_version_fk",
		db_index = false,
		null = true
	)]
	pub inherited_version: ForeignKeyField<SpaceBaseVersion>,
	#[field(null = true)]
	pub inherited_snapshot: Option<Json<Value>>,
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "scratch_space_id"],
		db_constraint = "task_layer_patch_version_fk",
		db_index = false,
		null = true
	)]
	pub patch_version: ForeignKeyField<SpaceBaseVersion>,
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
	/// Failed attempts to save the checkpoint again from the volume, set once
	/// a retake has begun (#1402 decision 2).
	#[field(null = true)]
	pub retake_attempts: Option<i64>,
	/// The earliest the next retake may begin.
	#[field(null = true)]
	pub retake_at: Option<DateTime<Utc>>,
	/// When the last retake failed: the Layer "could not be saved" and keeps
	/// its volume until a person discards it.
	#[field(null = true)]
	pub unsaved_at: Option<DateTime<Utc>>,
	/// When a person discarded the unsaved Layer; its volume is gone and no
	/// copy exists.
	#[field(null = true)]
	pub discarded_at: Option<DateTime<Utc>>,
	#[field(field_type = "text", null = true)]
	pub discarded_by: Option<String>,
	/// Effective storage setting recorded as the growth ceiling when the Layer
	/// is created or backfilled; preserved across restarts, restores, and
	/// settings changes (#1578, ADR 0210).
	#[field(null = true)]
	pub storage_ceiling_bytes: Option<i64>,
	/// Calculated target allocation for restoring a reclaimed Layer onto a
	/// fresh volume (#1578, ADR 0210).
	#[field(null = true)]
	pub restore_bytes: Option<i64>,
	/// Adaptive volume measurement, growth, hold, and reclamation state
	/// (#1578, ADR 0210).
	#[field(null = true)]
	pub storage_state: Option<Json<Value>>,
	/// Physical storage pool backing this Layer's volume, used to coordinate
	/// concurrent expansions across Scratch Spaces (#1578, ADR 0210).
	#[field(field_type = "text", null = true, index = true)]
	pub storage_pool: Option<String>,
	/// Unsettled storage increment reserved for an in-flight expansion; `None`
	/// means no expansion increment is pending (#1578, ADR 0210).
	#[field(null = true)]
	pub pending_bytes: Option<i64>,
	/// Recent usage history summary carried for adaptive sizing decisions
	/// (#1578, ADR 0210).
	#[field(null = true)]
	pub storage_history: Option<Json<Value>>,
	/// Key scoping adaptive starting-size history to a Participant within its
	/// Work Queue (#1578, ADR 0210).
	#[field(field_type = "text", null = true, index = true)]
	pub history_key: Option<String>,
	/// Status of the Layer's storage volume (for missing-volume detection
	/// and release under #1577).
	#[field(field_type = "text", null = true)]
	pub volume_status: Option<String>,
	/// Why preservation of a missing volume is blocked, from its last failed
	/// attempt. A person may then discard the Layer (#1710).
	#[field(field_type = "text", null = true)]
	pub preservation_blocked: Option<String>,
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
	#[rel(
		foreign_key,
		shared_fields = ["tenant", "scratch_space_id", "task_id"],
		db_constraint = "execution_task_pods_layer_fk",
		db_index = false,
		null = true
	)]
	pub layer: ForeignKeyField<TaskLayer>,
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
	/// CPU the Pod's requests started at: what the Scratch Space budget counts
	/// for this Pod (#1503 decision 8).
	#[field(null = true)]
	pub start_cpu_millis: Option<i32>,
	/// Memory the Pod's requests started at (#1503 decision 8).
	#[field(null = true)]
	pub start_memory_bytes: Option<i64>,
	#[field(null = true)]
	pub floor_cpu_millis: Option<i32>,
	#[field(null = true)]
	pub floor_memory_bytes: Option<i64>,
	/// The Pod's current requests as its Runner last reported them (#1503).
	#[field(null = true)]
	pub reservation_cpu_millis: Option<i32>,
	/// The Pod's current memory request as its Runner last reported it (#1503).
	#[field(null = true)]
	pub reservation_memory_bytes: Option<i64>,
	/// When this incarnation first reported Ready; an incarnation that stayed
	/// Ready for ten minutes resets the placement backoff (#1503 decision 12).
	#[field(null = true)]
	pub ready_since: Option<DateTime<Utc>>,
	/// UID-bound base update decision, committed before lease confirmation.
	#[field(null = true)]
	pub base_update: Option<Json<Value>>,
	/// The delay between this Task's consecutive placements; it doubles per
	/// early end up to five minutes (#1503 decision 12).
	#[field]
	pub placement_backoff_ms: i64,
	/// The earliest time this Task's next placement may start (#1503 decision 12).
	#[field(null = true)]
	pub next_placement_at: Option<DateTime<Utc>>,
	/// When the Runner confirmed this Pod no longer exists: a lost row stops
	/// occupying the budget at once instead of after six minutes (#1503 D15).
	#[field(null = true)]
	pub gone_at: Option<DateTime<Utc>>,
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
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "execution_layer_checkpoints_layer_id_fk",
		db_index = false,
		on_delete = Cascade
	)]
	pub layer: ForeignKeyField<TaskLayer>,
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

/// Preserved capture evidence and Space Base associations for a Task Layer (#1577).
#[model(app_label = "execution", table_name = "execution_layer_captures")]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LayerCapture {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	#[rel(
		foreign_key,
		shared_fields = ["tenant"],
		db_constraint = "execution_layer_captures_layer_id_fk",
		db_index = false,
		on_delete = Cascade
	)]
	pub layer: ForeignKeyField<TaskLayer>,
	#[field]
	pub stint_id: Uuid,
	#[field]
	pub pod_id: Uuid,
	#[field]
	pub pod_generation: i64,
	#[field]
	pub task_generation: i64,
	#[field(field_type = "text")]
	pub kind: String,
	#[field(field_type = "text", null = true)]
	pub digest: Option<String>,
	#[field(null = true)]
	pub base_version_id: Option<Uuid>,
	#[field(null = true)]
	pub inherited_version_id: Option<Uuid>,
	#[field]
	pub captured_at: DateTime<Utc>,
}
