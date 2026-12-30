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
	/// The checkpoint whose Checkpoint Tree is still building this version
	/// (ADR 0255 §3b). Nothing but its Materializer may use it until the
	/// tree is published; `None` once published.
	#[field(null = true)]
	pub constructing_for: Option<Uuid>,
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
	/// Private investigation layers can only be discarded.
	#[field(null = true)]
	pub judgment_source: Option<Uuid>,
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
	/// The last file a Fold had published into the Space when this Layer took its
	/// Space Base, as a position in the lineage log (ADR 0253 Section 3). The ID of
	/// the version does not tell: a version is used again when its files return.
	#[field(null = true)]
	pub space_ancestor_seq: Option<i64>,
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
	#[field]
	pub storage_bytes: i64,
	#[field(field_type = "text", null = true)]
	pub stint_delta: Option<String>,
	#[field]
	pub last_active_at: DateTime<Utc>,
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
	/// Where the Layer is in its life (#1731): active, stowed, saving,
	/// unsaved, recovering, releasing or released. Written only by
	/// `task_pods::lifecycle` with a value `lifecycle::next` returned.
	#[field(field_type = "text")]
	pub state: String,
	/// Why the volume is going: `stow` keeps the Task, `end` ends the Layer.
	#[field(field_type = "text", null = true)]
	pub purpose: Option<String>,
	/// What a released Layer kept: saved, discarded, missing or empty.
	#[field(field_type = "text", null = true)]
	pub outcome: Option<String>,
	#[field]
	pub task_ended: bool,
	/// A person, or the deletion of the Thread, discarded the Layer.
	#[field]
	pub discarded: bool,
	#[field]
	pub thread_deleted: bool,
	#[field]
	pub has_volume: bool,
	/// The volume claim a Pod reported mounting; known once a sandbox could write.
	#[field(field_type = "text", null = true)]
	pub claim_uid: Option<String>,
	/// A volume of this Layer vanished before it was saved.
	#[field]
	pub lost: bool,
	/// The copy the next placement of a Stowed Layer restores from.
	#[field(field_type = "text", null = true)]
	pub restore: Option<String>,
	/// The phase the Layer entered last (`lifecycle::Phase`) and when.
	#[field(null = true)]
	pub phase: Option<Json<Value>>,
	#[field(null = true)]
	pub phase_since: Option<DateTime<Utc>>,
	/// The slot waited too long in `phase` and was warned about once.
	#[field]
	pub warned: bool,
	/// Storage growth: steady, short or growing (ADR 0210).
	#[field(field_type = "text")]
	pub storage_phase: String,
	#[field(null = true)]
	pub storage_target: Option<i64>,
	/// Writes are held because the volume is almost full.
	#[field]
	pub storage_held: bool,
	#[field(null = true)]
	pub storage_clear_since: Option<DateTime<Utc>>,
	/// Completion committed before a copy was available to Fold (#1735).
	#[field]
	pub fold_pending: bool,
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
	#[field(null = true)]
	pub lease_expires_at: Option<DateTime<Utc>>,
	#[field]
	pub last_active_at: DateTime<Utc>,
	/// The Kubernetes Pod of the current incarnation, once reported.
	#[field(field_type = "text", null = true)]
	pub uid: Option<String>,
	#[field(field_type = "text", null = true)]
	pub node: Option<String>,
	/// Readiness is data: a Running Pod that stops answering stays Running.
	#[field]
	pub ready: bool,
	/// When an ended Task stops its Pod (ADR 0181, #1577).
	#[field(null = true)]
	pub stop_at: Option<DateTime<Utc>>,
	/// Ended incarnations not yet proved stopped (`lifecycle::Incarnation`).
	#[field]
	pub retiring: Json<Value>,
	/// When the Runner acknowledged `EnsurePod` for this generation. Absence
	/// from a complete Runner snapshot means gone only after this.
	#[field(null = true)]
	pub ensured_at: Option<DateTime<Utc>>,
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
	/// The Pod incarnation the checkpoint was asked of, when there was one.
	#[field(null = true)]
	pub pod_id: Option<Uuid>,
	#[field(null = true)]
	pub pod_generation: Option<i64>,
	#[field]
	pub task_generation: i64,
	/// When the checkpoint was recorded: the Stint end, or the final request.
	#[field]
	pub ended_at: DateTime<Utc>,
	/// While `requested`, the answer deadline; otherwise the next attempt.
	#[field(null = true)]
	pub retry_at: Option<DateTime<Utc>>,
	/// pending, saved, lost or missing (#1731).
	#[field(field_type = "text")]
	pub state: String,
	#[field(field_type = "text", null = true)]
	pub digest: Option<String>,
	/// `stint` (taken at a Stint end), `copy` (taken on demand), or `final`
	/// (taken once no sandbox can write).
	#[field(field_type = "text")]
	pub kind: String,
	#[field(null = true)]
	pub stint_id: Option<Uuid>,
	/// The Task generation a final copy belongs to.
	#[field(null = true)]
	pub final_generation: Option<i64>,
	/// Capture order within the Layer.
	#[field]
	pub position: i64,
	#[field]
	pub requested: bool,
	/// Counted failures.
	#[field]
	pub attempts: i32,
	/// Capture provenance, fixed when the copy is saved (ADR 0255 §2b): the
	/// inputs its Checkpoint Tree derives from. `None` on rows saved before
	/// provenance was recorded.
	#[field(null = true)]
	pub input_base_version_id: Option<Uuid>,
	#[field(null = true)]
	pub input_inherited_version_id: Option<Uuid>,
	/// The Layer's patch version and boot patch when the copy was asked for.
	#[field(null = true)]
	pub input_patch_provenance: Option<Json<Value>>,
	#[field(null = true)]
	pub space_ancestor_id: Option<Uuid>,
	/// See [`TaskLayer::space_ancestor_seq`].
	#[field(null = true)]
	pub space_ancestor_seq: Option<i64>,
	#[field(null = true)]
	pub capture_task_generation: Option<i64>,
	#[field(null = true)]
	pub derivation_format_version: Option<i32>,
	#[field(null = true)]
	pub archive_bytes: Option<i64>,
	/// not_requested, pending, ready, quota_blocked or failed. Written only
	/// by `task_pods::lifecycle` with a value `lifecycle::next` returned.
	#[field(field_type = "text")]
	pub materialization_state: String,
	/// Counted archive failures of the materialization.
	#[field]
	pub materialization_attempts: i32,
	#[field(field_type = "text", null = true)]
	pub materialization_error_kind: Option<String>,
	#[field(field_type = "text", null = true)]
	pub materialization_error_detail: Option<String>,
	#[field(null = true)]
	pub materialization_requested_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub materialization_updated_at: Option<DateTime<Utc>>,
	/// The published Checkpoint Tree, present exactly when `ready`.
	#[field(null = true)]
	pub output_upper_manifest_version_id: Option<Uuid>,
	#[field(null = true)]
	pub output_effective_work_version_id: Option<Uuid>,
	#[field(null = true)]
	pub output_inherited_layout_version_id: Option<Uuid>,
	/// Bytes of the distinct file blobs the archive contributed.
	#[field(null = true)]
	pub retained_bytes: Option<i64>,
	/// Uncompressed bytes a restore writes, each hardlinked range once.
	#[field(null = true)]
	pub restore_uncompressed_bytes: Option<i64>,
}

/// A command the server repeats until the Runner, or the blob store, answers
/// it (#1731). Written with the slot change that issued it.
#[model(app_label = "execution", table_name = "execution_task_layer_commands")]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TaskLayerCommand {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	/// The Task Layer whose slot issued it; none for a Warm Pod.
	#[field(null = true)]
	pub layer_id: Option<Uuid>,
	#[field(null = true)]
	pub pod_id: Option<Uuid>,
	/// A `lifecycle::Command`.
	#[field]
	pub command: Json<Value>,
	#[field]
	pub attempts: i32,
	#[field]
	pub next_attempt_at: DateTime<Utc>,
	#[field]
	pub created_at: DateTime<Utc>,
	/// `lifecycle` for the Layer outbox, `materialize_checkpoint` for the
	/// dedicated Materializer (ADR 0255 §3b).
	#[field(field_type = "text")]
	pub command_kind: String,
	/// The checkpoint a materialize command derives.
	#[field(null = true)]
	pub checkpoint_id: Option<Uuid>,
	/// The Materializer's heartbeat-renewed claim.
	#[field(null = true)]
	pub claim_token: Option<Uuid>,
	#[field(null = true)]
	pub claim_expires_at: Option<DateTime<Utc>>,
	/// The Runner's last answer to an `EnsurePod`, when only a person can end
	/// it (#2824). A worker that waits for the first volume claim reads it here.
	#[field(null = true)]
	pub refusal: Option<Json<Value>>,
}

/// A Stint that ended and is waiting to become a `StintEnded` event (#1731).
/// A database trigger writes it when the Stint closes.
#[model(app_label = "execution", table_name = "execution_layer_stint_ends")]
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LayerStintEnd {
	/// The Stint.
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	#[field]
	pub layer_id: Uuid,
	#[field]
	pub ended_at: DateTime<Utc>,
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
	/// The Space ancestor the capture was taken under; pinned with the
	/// lowers so a checkpoint can name it (ADR 0255 §2b).
	#[field(null = true)]
	pub space_ancestor_id: Option<Uuid>,
	/// The patch version the capture provenance names, pinned likewise.
	#[field(null = true)]
	pub patch_version_id: Option<Uuid>,
	#[field]
	pub captured_at: DateTime<Utc>,
}

/// One observation renews both the Pod and its attached Layer (#1920).
#[model(app_label = "execution", table_name = "execution_pod_heartbeats")]
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PodHeartbeat {
	#[field(primary_key = true)]
	pub pod_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	#[field]
	pub generation: i64,
	#[field(null = true)]
	pub observed_at: Option<DateTime<Utc>>,
	#[field(null = true)]
	pub lease_expires_at: Option<DateTime<Utc>>,
}

#[model(app_label = "execution", table_name = "execution_staging_claims")]
#[derive(serde::Serialize, serde::Deserialize)]
pub struct StagingClaim {
	#[field(primary_key = true, field_type = "text")]
	pub id: String,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field]
	pub scratch_space_id: Uuid,
	#[field]
	pub owner: Uuid,
	#[field]
	pub until: DateTime<Utc>,
}
