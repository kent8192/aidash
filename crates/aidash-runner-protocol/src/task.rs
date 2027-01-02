//! Placement envelopes, operation payloads and observations. The server owns transitions.
use serde::{Deserialize, Deserializer, Serialize, de::Error};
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeKind {
	#[default]
	Gvisor,
	MicroVm,
}

impl RuntimeKind {
	pub fn is_default(&self) -> bool {
		*self == Self::Gvisor
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceleratorRequest {
	pub resource: String,
	pub count: std::num::NonZeroU32,
}

/// Extra CPU millicores reserved on top of `ScratchSettings` for the `acp-auth`
/// Authentication environment container in a 2-container delegated Execution Pod (ADR 0298).
pub const DELEGATED_AUTH_CPU_MILLIS: u32 = 500;
/// Extra memory bytes (1 GiB) reserved on top of `ScratchSettings` for the `acp-auth`
/// Authentication environment container in a 2-container delegated Execution Pod (ADR 0298).
pub const DELEGATED_AUTH_MEMORY_BYTES: u64 = 1 << 30;

fn is_false(value: &bool) -> bool {
	!*value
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
	#[serde(default, skip_serializing_if = "is_false")]
	pub delegated_auth: bool,
	#[serde(default, skip_serializing_if = "RuntimeKind::is_default")]
	pub runtime: RuntimeKind,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub accelerators: Vec<AcceleratorRequest>,
	/// Target CPU architectures supported by the pinned image (`amd64`, `arm64`).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub architectures: Vec<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tenant_id: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub task_reservation: Option<ReservationPolicy>,
	/// Absent from Warm Pod settings and from a worker's own request; the
	/// server's Task Pod command names its incarnation.
	#[serde(flatten, deserialize_with = "incarnation")]
	pub incarnation: Option<Incarnation>,
}

/// The generation pair and Task Layer claim an `EnsurePod` command names (#1731).
#[derive(Clone, Serialize, Deserialize)]
pub struct Incarnation {
	pub pod_generation: u64,
	pub task_generation: u64,
	/// The claim to mount, never replaced by a new one. `None` mounts the
	/// Layer's claim, and creates it only for a `fresh` or restored Layer.
	pub claim_uid: Option<String>,
	/// Where restored bytes came from; never set together with `fresh`.
	pub restore: Option<String>,
	pub fresh: bool,
}

/// A flattened `Option` reads an incomplete incarnation as none, which would
/// drop the claim the command names. Only a request without any of it has none.
fn incarnation<'de, D: Deserializer<'de>>(fields: D) -> Result<Option<Incarnation>, D::Error> {
	#[derive(Deserialize)]
	struct Named {
		pod_generation: Option<u64>,
		task_generation: Option<u64>,
		claim_uid: Option<String>,
		restore: Option<String>,
		fresh: Option<bool>,
	}
	match Named::deserialize(fields)? {
		Named {
			pod_generation: Some(pod_generation),
			task_generation: Some(task_generation),
			claim_uid,
			restore,
			fresh: Some(fresh),
		} => Ok(Some(Incarnation {
			pod_generation,
			task_generation,
			claim_uid,
			restore,
			fresh,
		})),
		Named {
			pod_generation: None,
			task_generation: None,
			claim_uid: None,
			restore: None,
			fresh: None,
		} => Ok(None),
		_ => Err(D::Error::custom("incomplete Task Pod incarnation")),
	}
}

#[derive(Clone, Serialize, Deserialize)]
pub struct OperationRequest {
	pub operation_id: String,
}

/// `POST /v3/tasks/{task}/acp/start`: run an External Agent turn inside the Run's Execution Pod
/// (ADR 0295 PL1/PL3/OA8). `aidash-acp control` executes outside the guest rootfs, receives
/// `control.token` on stdin (never in guest environment), and spawns only the harness child via
/// `guest-exec`. Status and cancellation use `POST /v3/tasks/{task}/acp/{status,cancel}` with
/// [`OperationRequest`].
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpStart {
	pub scratch_space_id: String,
	pub run_id: String,
	#[serde(deserialize_with = "crate::job::canonical_id")]
	pub operation_id: Uuid,
	pub harness: String,
	pub timeout_seconds: u32,
	#[serde(default, skip_serializing_if = "is_false")]
	pub delegated_auth: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub gateway: Option<crate::job::Gateway>,
	pub control: crate::job::AcpControl,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub proxy_credential: Option<crate::EgressCredential>,
}

impl std::fmt::Debug for AcpStart {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("AcpStart")
			.field("scratch_space_id", &self.scratch_space_id)
			.field("run_id", &self.run_id)
			.field("operation_id", &self.operation_id)
			.field("harness", &self.harness)
			.field("timeout_seconds", &self.timeout_seconds)
			.field("delegated_auth", &self.delegated_auth)
			.field("gateway", &self.gateway)
			.field("control", &self.control)
			.field("proxy_credential", &self.proxy_credential)
			.finish()
	}
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SpaceRequest {
	pub scratch_space_id: String,
}

/// `POST /v2/pods/request-system-reset`. The Runner refuses it: only the server
/// resets a Task Layer.
#[derive(Clone, Serialize, Deserialize)]
pub struct SystemReset {
	pub scratch_space_id: Uuid,
	pub pod_uid: Uuid,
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
pub struct Deleted {
	pub deleted: bool,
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

/// `files/clear-thread`: delete a Thread's files from the Task Layer of a
/// running Pod. With a ticket, only from the volume the server probed, and at
/// most once.
#[derive(Clone, Serialize, Deserialize)]
pub struct ClearThread {
	pub settings: EnsurePod,
	pub thread_id: Uuid,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub wipe_ticket: Option<ThreadWipe>,
}

/// The receipt to leave on the volume, and what the server saw there before.
#[derive(Clone, Serialize, Deserialize)]
pub struct ThreadWipe {
	/// Decimal digits.
	pub ticket: String,
	#[serde(flatten)]
	pub expected: ThreadWipePrecondition,
}

/// `files/clear-status`: whether a volume carries this ticket's receipt.
#[derive(Clone, Serialize, Deserialize)]
pub struct ClearStatus {
	pub thread_id: Uuid,
	pub wipe_ticket: String,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub include_precondition: bool,
}

/// The Runner's answer about a Thread wipe on one Task Layer volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadWipeStatus {
	/// The volume exists and carries this ticket's wipe receipt.
	pub wiped: bool,
	pub volume: VolumePresence,
}

/// Whether the Task Layer's volume exists. An absent volume proves nothing
/// about a wipe: a stored copy of the Layer may still hold the files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumePresence {
	Present,
	Absent,
}

/// A conditional clear is valid only for this exact volume and prior receipt.
#[derive(Clone, Serialize, Deserialize)]
pub struct ThreadWipeProbe {
	#[serde(flatten)]
	pub status: ThreadWipeStatus,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub precondition: Option<ThreadWipePrecondition>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ThreadWipePrecondition {
	pub claim_uid: String,
	/// The receipt of the last wipe of this Thread on the volume.
	pub receipt: Option<String>,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
	pub bytes: u64,
	/// Writable overlay root filesystem usage in bytes (outside `/work`), when measured.
	#[serde(default)]
	pub root_bytes: u64,
}

/// `POST /v3/tasks/{task}/scratch/fingerprint`: survey `/work` without reading file contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchFingerprintRequest {
	pub scratch_space_id: String,
	pub quota_bytes: u64,
}

/// Answer to `scratch/fingerprint`: metadata digest, newest change timestamp, and open writers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchFingerprint {
	pub digest: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub newest_change_unix: Option<i64>,
	/// Sub-second newest change timestamp in Unix milliseconds (rounded up so
	/// quiet-window checks never under-wait due to sub-second truncation).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub newest_change_unix_ms: Option<i64>,
	pub bytes: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub open_writers: Option<u32>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub excluded: Vec<String>,
	#[serde(default)]
	pub excluded_more: u32,
}

/// Maximum decoded JSON bytes allowed in `X-Aidash-Archive-Facts` (shared sender/receiver bound).
pub const MAX_ARCHIVE_FACTS_HEADER_BYTES: usize = 64 * 1024;
/// Headroom for tar headers and gzip framing on top of the archive quota (shared sender/receiver).
pub const ARCHIVE_STREAM_OVERHEAD_BYTES: u64 = 128 << 20;
/// Hard ceiling on a single archive stream to protect spool disk even on huge quotas.
pub const ARCHIVE_STREAM_CEILING_BYTES: u64 = 64 << 30;

/// Compute the unified compressed archive stream ceiling shared by Runner (`POST`/`PUT`)
/// and Worker client (`scratch_archive_read_with_options`) so both ends agree on valid
/// tar+gzip sizes across all configured quotas and Pod capacities (ADR 0295 R3-L1).
pub const fn scratch_archive_stream_limit(quota_bytes: u64, pod_storage_bytes: Option<u64>) -> u64 {
	let base = match pod_storage_bytes {
		Some(cap) if cap < quota_bytes => cap,
		_ => quota_bytes,
	};
	let with_overhead = base
		.saturating_add(base / 16)
		.saturating_add(ARCHIVE_STREAM_OVERHEAD_BYTES);
	if with_overhead > ARCHIVE_STREAM_CEILING_BYTES {
		ARCHIVE_STREAM_CEILING_BYTES
	} else {
		with_overhead
	}
}

fn default_true() -> bool {
	true
}

/// `POST /v3/tasks/{task}/scratch/archive`: pack `/work` as a verified gzip tar stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchArchiveReadRequest {
	pub scratch_space_id: String,
	pub quota_bytes: u64,
	/// When set, refuse with `scratch_archive_unstable` if `/work` changed since this fingerprint.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub expected_fingerprint: Option<String>,
	/// When true, require `open_writers == Some(0)` before and after packing.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub require_quiet: bool,
	/// When true, skip default checkpoint exclusions and `.archiveignore` (live Pod sync).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub unfiltered: bool,
}

/// Metadata header (`X-Aidash-Archive-Facts`, base64 JSON) returned by `POST scratch/archive`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchArchiveFacts {
	pub sha256: String,
	pub bytes: u64,
	pub fingerprint: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub excluded: Vec<String>,
	#[serde(default)]
	pub excluded_more: u32,
}

/// Structured error detail carried in Runner refusals for `scratch_archive_*` error codes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScratchArchiveErrorDetail {
	InvalidRules {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		line: Option<u32>,
	},
	QuotaExceeded {
		bytes: u64,
		limit: u64,
		#[serde(default, skip_serializing_if = "Vec::is_empty")]
		largest: Vec<(String, u64)>,
	},
	TooManyFiles {
		limit: usize,
	},
	UnsupportedFile {
		path: String,
	},
	Unstable,
}

/// Request envelope header (`X-Aidash-Task-Request`, base64 JSON) for `PUT /v3/tasks/{task}/scratch/archive`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchArchiveWriteRequest {
	pub scratch_space_id: String,
	pub quota_bytes: u64,
	/// When true, empty `/work` before unpacking so removed files disappear cleanly.
	#[serde(default)]
	pub replace: bool,
}

/// Answer to `PUT /v3/tasks/{task}/scratch/archive`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchArchiveWritten {
	pub bytes: u64,
	pub sha256: String,
}

/// `POST /v3/tasks/{task}/packages`: inspect installed OS packages in the Pod rootfs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackagesRequest {
	pub scratch_space_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedPackage {
	pub manager: String,
	pub name: String,
	pub version: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageInventoryResponse {
	#[serde(default)]
	pub packages: Vec<ObservedPackage>,
	/// False when a present package database was truncated, unreadable, or capped.
	#[serde(default = "default_true")]
	pub complete: bool,
	/// Package managers whose databases existed on disk during this scan.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub present_managers: Vec<String>,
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
	pub detail: Option<String>,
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

/// `layer/quiesce` carries only the envelope.
#[derive(Clone, Serialize, Deserialize)]
pub struct Quiesce {}

/// `layer/checkpoint` streams a tar archive of the checkpoint it names.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SnapshotRequest {
	Layer {
		checkpoint: Checkpoint,
		/// The volume incarnation to read; another one answers `layer_gone`.
		claim_uid: Option<String>,
		task_generation: u64,
		versions: Versions,
	},
	Stint {
		stint_id: Uuid,
		/// As in `Layer`.
		claim_uid: Option<String>,
	},
}

/// Which checkpoint a snapshot belongs to; the Runner reads a copy as a Stint.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "of", content = "id", rename_all = "snake_case")]
pub enum Checkpoint {
	Stint(Uuid),
	Final(u64),
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Versions {
	pub base: Option<Uuid>,
	pub inherited: Option<Uuid>,
}

/// `pods/suspend`: stop all guest processes and fence new starts/writes while keeping the volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuspendPod {
	pub scratch_space_id: Uuid,
	pub pod_generation: u64,
	pub run_id: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuspendOutcome {
	Suspended,
	Discarded,
	Absent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodSuspended {
	pub outcome: SuspendOutcome,
	#[serde(default)]
	pub terminated: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reason: Option<String>,
}

/// `pods/renew`: extend the Pod's execution lease while a Worker still holds the Run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewPod {
	pub scratch_space_id: Uuid,
	pub pod_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodRenewed {
	pub lease_expires_at: i64,
}

/// `pods/stop` and `pods/delete`: the Space, generation, and reason to end.
#[derive(Clone, Serialize, Deserialize)]
pub struct PodLifecycle {
	pub scratch_space_id: Uuid,
	pub pod_generation: u64,
	pub reason: String,
}

/// What `pods/stop` or `pods/delete` ended; `gone` when no Pod was there.
#[derive(Clone, Serialize, Deserialize)]
pub struct PodEnded {
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub gone: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub stopped: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub deleted: bool,
}

/// `pods/retire`: end the Pods of every generation up to this one, which is at
/// most the generation of the placement.
#[derive(Clone, Serialize, Deserialize)]
pub struct RetirePods {
	pub scratch_space_id: Uuid,
	pub through_generation: u64,
	pub reason: String,
	/// Stop and discard immediately without capturing a final checkpoint (e.g., image withdrawal).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub discard: bool,
}

/// The generations that still had a Pod, newest first.
#[derive(Clone, Serialize, Deserialize)]
pub struct PodsRetired {
	pub stopped: Vec<u64>,
}

/// `layer/release`: delete the claim the server named, for its generation.
#[derive(Clone, Serialize, Deserialize)]
pub struct LayerRelease {
	pub scratch_space_id: Uuid,
	/// `null` when the server never observed the claim. The key itself is
	/// required, so an incomplete request never deletes a volume.
	#[serde(deserialize_with = "Option::deserialize")]
	pub claim_uid: Option<String>,
	pub task_generation: u64,
}

/// `layer/release` answers `gone` when no matching claim was left.
#[derive(Clone, Serialize, Deserialize)]
pub struct Released {
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub released: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub gone: bool,
}

/// `POST /v3/task-pool/reconcile`.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PoolRequest {
	Warm {
		pod_id: Uuid,
		generation: u64,
		scratch_space_id: Uuid,
		settings: Box<EnsurePod>,
	},
	Retire {
		pod_id: Uuid,
		generation: u64,
		scratch_space_id: Uuid,
	},
}

/// `GET /v3/task-pods/observations?boot=&after=` (#1731).
#[derive(Clone, Serialize, Deserialize)]
pub struct ObservationPoll {
	/// The Runner start; a new value resets the cursor.
	pub boot: Uuid,
	/// The cursor to pass as `after` next time.
	pub next: u64,
	pub observed_at: i64,
	/// Every call that may create a Pod had returned before this time.
	pub settled_at: i64,
	/// Every kind has been listed at least once since the Runner started.
	pub complete: bool,
	pub snapshot: Snapshot,
	pub observations: Vec<ObservationEvent>,
	pub warm_pool_size: u8,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Snapshot {
	pub pods: Vec<SnapshotPod>,
	pub volumes: Vec<SnapshotVolume>,
	pub nodes: Vec<SnapshotNode>,
}

/// A labelled Pod that may still run. A Warm Pod has no Task generation and
/// reports no Task Layer.
#[derive(Clone, Serialize, Deserialize)]
pub struct SnapshotPod {
	pub pod_id: Uuid,
	pub task_layer_id: Option<Uuid>,
	pub pod_generation: u64,
	pub task_generation: Option<u64>,
	pub uid: Option<String>,
	pub node: Option<String>,
	pub ready: bool,
	pub claim_uid: Option<String>,
	pub reservation: Option<Reservation>,
	/// `unschedulable` or `resize_deferred`.
	pub capacity: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub base: Option<BaseObservation>,
	/// Whole seconds since the last command ended, 0 while one or a viewer
	/// holds the Pod. Absent until a command can run on it (ADR 0181).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub idle_seconds: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SnapshotVolume {
	pub task_layer_id: Uuid,
	pub claim_uid: Option<String>,
	pub bytes: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SnapshotNode {
	pub name: String,
	pub uid: Option<String>,
	pub boot_id: Option<String>,
}

/// One change the Runner saw. `aidash-domain` decodes `kind` and its fields
/// into an Observation; this envelope carries the identity every kind shares.
#[derive(Clone, Serialize, Deserialize)]
pub struct ObservationEvent {
	pub pod_id: Option<Uuid>,
	pub task_layer_id: Option<Uuid>,
	pub pod_generation: Option<u64>,
	pub task_generation: Option<u64>,
	/// RFC 3339.
	pub observed_at: String,
	pub kind: String,
	#[serde(flatten)]
	pub detail: serde_json::Map<String, serde_json::Value>,
}
