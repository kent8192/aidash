//! Placement envelopes, operation payloads and observations. The server owns transitions.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
pub struct TaskRequest<T> {
	pub placement: Placement,
	pub lease_expires_at: i64,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub confirmed_layer_owner: Option<LayerOwner>,
	#[serde(flatten)]
	pub request: T,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LayerOwner {
	pub fence: Fence,
	pub layer_id: Uuid,
	pub scratch_space_id: Uuid,
	pub expires_at: i64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Fence {
	pub task_id: Uuid,
	pub task_generation: u64,
	pub pod_id: Uuid,
	pub pod_generation: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Placement {
	#[serde(flatten)]
	pub fence: Fence,
	pub scratch_space_id: Uuid,
	pub layer_id: Uuid,
	pub capacity: Capacity,
	pub base_manifest: String,
	pub manifest_bytes: u64,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub patch: Option<LayerPatch>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub inherited: Option<LayerPatch>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LayerPatch {
	pub id: Uuid,
	pub digest: String,
	pub manifest_bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Capacity {
	pub cpu_millis: u32,
	pub memory_bytes: u64,
	pub storage_bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ReservationPolicy {
	pub start_cpu_millis: u32,
	pub start_memory_bytes: u64,
	pub floor_cpu_millis: u32,
	pub floor_memory_bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EnsurePod {
	pub scratch_space_id: String,
	pub image: String,
	pub command_slots: u32,
	pub cpu: u32,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub cpu_millis: Option<u32>,
	pub memory_bytes: u64,
	pub capacity_bytes: u64,
	pub docker_enabled: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tenant_id: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub fallback_images: Option<Vec<String>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub task_reservation: Option<ReservationPolicy>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OperationRequest {
	pub operation_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SpaceRequest {
	pub scratch_space_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RunRequest {
	pub scratch_space_id: String,
	pub run_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BrowserRequest {
	pub run_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RefuseCommand {
	pub operation_id: String,
	pub scratch_space_id: String,
	pub run_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct StopRun {
	pub scratch_space_id: String,
	pub run_id: String,
	pub reason: super::RunStopReason,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Stopped {
	pub stopped: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OperationStatus {
	pub operation_id: String,
	pub status: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Deleted {
	pub deleted: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LeaseReport {
	pub observed_at: i64,
	pub pods: Vec<TaskPodObservation>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub warm_pool_size: Option<u32>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TaskPodObservation {
	pub pod_id: Uuid,
	pub generation: i64,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub ready: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub gone: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ended: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub capacity: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub reservation: Option<Reservation>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub base: Option<BaseObservation>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BaseObservation {
	pub pod_uid: Uuid,
	pub base_digest: String,
	pub compatible: bool,
	#[serde(default)]
	pub update_pending: bool,
	#[serde(default)]
	pub immediate_update_requested: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub first_update_detected_at: Option<i64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub compatibility_status: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub update_deadline: Option<i64>,
	pub live_processes: Vec<LiveProcess>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveProcess {
	pub operation_id: Uuid,
	pub background: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub deadline: Option<i64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Reservation {
	pub cpu_millis: u32,
	pub memory_bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PodGeneration {
	pub pod_id: Uuid,
	pub generation: i64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ConfirmLeases {
	pub expires_at: i64,
	pub pods: Vec<PodGeneration>,
	pub retire: Vec<PodGeneration>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LeaseConfirmation {
	pub confirmed: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CheckpointRequest {
	pub stint_id: Uuid,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub versions: Option<Versions>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub inspect_only: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub snapshot: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Versions {
	pub base: Uuid,
	pub inherited: Option<Uuid>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CheckpointObservation {
	pub local: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub digest: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub bytes: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub versions: Option<Versions>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TaskLayerObservation {
	pub claim: String,
	pub data: Option<Archive>,
	pub marker: Option<Archive>,
	pub verified: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub versions: Option<Versions>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Archive {
	pub bytes: u64,
	pub digest: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LayerManifestRequest {
	pub stint_id: Uuid,
	pub offset: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LayerReadRequest {
	pub stint_id: Uuid,
	pub offset: u64,
	pub limit: u64,
	pub marker: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LayerChunk {
	pub data: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LayerManifest {
	pub entries: Vec<LayerEntry>,
	pub next: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LayerEntry {
	pub path: String,
	pub kind: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub size: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub offset: Option<u64>,
	pub metadata: Metadata,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Metadata {
	pub mode: u32,
	pub uid: u32,
	pub gid: u32,
	pub ctime_ns: Option<i64>,
	pub mtime: serde_json::Number,
	pub symlink: Option<String>,
	pub hardlink: Option<String>,
	pub fifo: bool,
	pub xattrs: std::collections::BTreeMap<String, String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct LayerRelease {
	pub stint_id: Uuid,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Released {
	pub released: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PruneChunk {
	pub digest: String,
	pub offset: u64,
	pub data: String,
	pub complete: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Prune {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub digest: Option<String>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub confirm_missing: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Quiescent {
	pub quiescent: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PriorLayer {
	pub action: String,
	pub pod_id: Uuid,
	pub pod_generation: u64,
	pub stint_id: Uuid,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub offset: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub limit: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub marker: Option<bool>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Address {
	pub address: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ViewerHeartbeat {
	pub scratch_space_id: String,
	pub viewer_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ChangeRequest {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub run_id: Option<Uuid>,
	pub scratch_space_id: String,
	pub offset: u64,
	pub limit: u32,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ClearThread {
	pub settings: EnsurePod,
	pub thread_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub wipe_ticket: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ClearStatus {
	pub thread_id: String,
	pub wipe_ticket: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Cleared {
	pub cleared: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Cancelled {
	pub cancelled_waiting: bool,
}
type Counts = std::collections::BTreeMap<String, u64>;

#[derive(Clone, Serialize, Deserialize)]
pub struct Active {
	pub active: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PodStopped {
	pub stopped: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Usage {
	pub bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BackgroundEndedRequest {
	pub scratch_space_id: String,
	pub run_id: String,
	pub operation_id: String,
	pub pod_uid: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BackgroundEnded {
	pub ended: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PoolRequest {
	pub action: String,
	pub pod_id: Uuid,
	pub generation: i64,
	pub scratch_space_id: Uuid,
	pub settings: EnsurePod,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PoolResponse {
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub accepted: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub retired: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ExpandRequest {
	pub pod_id: Uuid,
	pub generation: i64,
	pub layer_id: Uuid,
	pub claim_uid: String,
	pub pool_id: String,
	pub target_bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ExpandResponse {
	#[serde(flatten)]
	pub request: ExpandRequest,
	pub requested_bytes: u64,
	pub provisioned_bytes: u64,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub rejected: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct StorageCapacity {
	pub adaptive: bool,
	pub minimum_bytes: u64,
	pub unit_bytes: u64,
	pub largest_free_bytes: Option<u64>,
	pub layers: Vec<StorageReading>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct StorageReading {
	pub pod_id: Uuid,
	pub generation: i64,
	pub layer_id: Uuid,
	pub claim_uid: String,
	pub pool_id: String,
	pub free_bytes: Option<u64>,
	pub observed_at: i64,
	pub capacity_bytes: u64,
	pub used_bytes: u64,
	pub available_bytes: u64,
	pub requested_bytes: u64,
	pub provisioned_bytes: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CapacityMetrics {
	pub unavailable: Counts,
	pub oldest_seconds: std::collections::BTreeMap<String, f64>,
	pub crashes_last_hour: Counts,
	pub max_crashes_last_hour: u64,
	pub sampled: u64,
	pub over_memory: u64,
	pub orphans_deleted: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AllocationHealth {
	pub scratch_space_id: Uuid,
	pub pod_uid: Option<String>,
	pub cause: Option<String>,
	pub asked: Option<String>,
	pub detail: Option<serde_json::Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub memory_bytes: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub memory_limit: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub threads: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub process_limit: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub commands: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ChangeLog {
	pub data: String,
	pub next_offset: u64,
	pub eof: bool,
}

#[derive(Serialize, Deserialize)]
pub struct McpReply {
	pub ready: bool,
	#[serde(flatten)]
	pub result: super::McpCallResult,
}

#[derive(Serialize, Deserialize)]
pub struct PriorObservation {
	pub pod: String,
	pub data: Option<Archive>,
	pub marker: Option<Archive>,
	pub verified: bool,
	pub versions: Option<Versions>,
}
