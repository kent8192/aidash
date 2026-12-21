//! Runtime boundary for a running Task's fenced Execution Pod.
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutionPodErrorCode {
	TerminationUnconfirmed,
	PodUnavailable,
	StaleGeneration,
	/// The Task Layer volume no longer exists, so its bytes cannot be read or pruned.
	LayerGone,
	/// The final check found a claim. Its identity must be re-established.
	LayerPresent,
	/// The claim or backing volume does not match the recorded placement.
	UnconfirmedLayerVolume,
	NodeCacheFull,
	/// The Space Base is still being sent to the Runner. A wait, not a failure (#1424).
	SpaceBaseStaging,
	/// The Space Base transfer made no progress in three 30 s windows (#1424).
	SpaceBaseStagingStalled,
	CommandConflict,
	InvalidRequest,
	Timeout,
	Interrupted,
	QueueFull,
	AdmissionFailed,
	AdmissionUnverified,
	CapacityMismatch,
	/// The cluster cannot provision the Scratch Space volume; the message is its reason (#1168).
	VolumeUnprovisionable,
	ChangeLogUnavailable,
	CommandNotFound,
	NotBackground,
	PodIdentityMissing,
	PodInterrupted,
	PurgeUnconfirmed,
	PurgeUnsupported,
	SettingsMismatch,
	StartupFailed,
	StartupTimeout,
	VolumeAttachFailed,
	VolumeMountFailed,
	ImageMissing,
	ImageUnauthorized,
	ImagePull,
	CrashLoop,
	Unschedulable,
	NodeLost,
	StopFailed,
	CommandInterrupted,
	RequestRejected,
	RunnerUnavailable,
	PythonUnavailable,
	SessionReset,
	InvalidPath,
	PreviewStartFailed,
	WatcherStartFailed,
	WheelDiskFull,
	RunnerDiskFull,
	PodProcessLimit,
	/// The operation id was refused before the Runner accepted it.
	CommandRefused,
	FileNotFound,
	InvalidFileRequest,
	ScratchDiskFull,
	FileTimeLimit,
	FileIoUnavailable,
	FileProtocolMismatch,
	RunnerProtocolMismatch,
	FileHelperFailed,
	PatchReceiptUnavailable,
	PodUpdating,
	BrowserBusy,
	BrowserCallFailed,
	BrowserNotStarted,
	BrowserStartFailed,
	BrowserStarting,
	BrowserStateFailed,
	BrowserUnavailable,
	ImageStatusUnavailable,
	LogUnavailable,
	McpBusy,
	McpCallFailed,
	McpStartFailed,
	McpUnavailable,
	PurgeInProgress,
	SessionInterrupted,
	/// A completed Python cell published a result the helper could not decode.
	PythonResultInvalid,
	/// A file helper hit an unexpected error that is not the caller's to fix.
	RunnerInternalError,
	Unknown(String),
}
#[derive(Debug, PartialEq, Eq)]
pub enum RecoveryOwner {
	Agent(&'static str),
	Environment,
	Person,
}

impl ExecutionPodErrorCode {
	pub fn recovery_owner(&self) -> RecoveryOwner {
		use ExecutionPodErrorCode::*;
		match self {
			InvalidPath => RecoveryOwner::Agent(
				"Allowed: a relative Scratch Space path without '..'. Example: notes/report.txt.",
			),
			FileNotFound => RecoveryOwner::Agent(
				"Allowed: an existing path in this Scratch Space. Example: run shell ls -la . and choose a listed name.",
			),
			InvalidRequest | RequestRejected | InvalidFileRequest => RecoveryOwner::Agent(
				"Allowed: the fields and limits in the tool schema. Example: for a file read start with offset 0 and max_bytes 65536.",
			),
			ScratchDiskFull => RecoveryOwner::Agent(
				"Allowed: a write that fits the remaining Scratch Space. Example: inspect du -sh ./build, remove unneeded files, then retry the same write.",
			),
			CommandConflict => RecoveryOwner::Agent(
				"Allowed: one argument set per operation ID. Example: poll the existing ID with shell_poll instead of resubmitting different work.",
			),
			CommandNotFound | NotBackground => RecoveryOwner::Agent(
				"Allowed: an operation ID from this Run of the required kind. Example: select an ID from process_list before polling or stopping it.",
			),
			CommandRefused => RecoveryOwner::Agent(
				"Allowed: a new command only while the Run is active. Example: check Run control, then submit the command again.",
			),
			PodProcessLimit => RecoveryOwner::Agent(
				"Allowed: fewer simultaneous processes than the limit above. Example: run make -j4 instead of make -j16.",
			),
			PythonUnavailable => RecoveryOwner::Agent(
				"Allowed: an interpreter installed in this Scratch Space. Example: run shell command command -v python3, then use code_interpreter.",
			),
			BrowserNotStarted => RecoveryOwner::Agent(
				"Allowed: browser calls after browser_start succeeds. Example: call browser_start, then retry the browser call.",
			),
			PythonResultInvalid => RecoveryOwner::Agent(
				"Allowed: a cell result that fits the output budget. Example: print at most 100 lines, then rerun the cell.",
			),
			FileHelperFailed => RecoveryOwner::Agent(
				"Allowed: retry the same patch with the same idempotency key to read the helper's receipt. Example: inspect the files before sending a different patch.",
			),

			SettingsMismatch | CapacityMismatch | VolumeUnprovisionable | PurgeUnsupported => {
				RecoveryOwner::Person
			}
			StaleGeneration
			| NodeCacheFull
			| SpaceBaseStaging
			| SpaceBaseStagingStalled
			| TerminationUnconfirmed
			| PodUnavailable
			| Timeout
			| Interrupted
			| QueueFull
			| AdmissionFailed
			| AdmissionUnverified
			| ChangeLogUnavailable
			| PodIdentityMissing
			| PodInterrupted
			| PurgeUnconfirmed
			| StartupFailed
			| VolumeAttachFailed
			| VolumeMountFailed
			| ImageMissing
			| ImageUnauthorized
			| ImagePull
			| CrashLoop
			| Unschedulable
			| NodeLost
			| StartupTimeout
			| StopFailed
			| CommandInterrupted
			| RunnerUnavailable
			| SessionReset
			| PreviewStartFailed
			| WatcherStartFailed
			| WheelDiskFull
			| RunnerDiskFull
			| FileTimeLimit
			| FileIoUnavailable
			| RunnerProtocolMismatch
			| FileProtocolMismatch
			| PatchReceiptUnavailable
			| PodUpdating
			| BrowserBusy
			| BrowserCallFailed
			| BrowserStartFailed
			| BrowserStarting
			| BrowserStateFailed
			| BrowserUnavailable
			| ImageStatusUnavailable
			| LogUnavailable
			| McpBusy
			| McpCallFailed
			| McpStartFailed
			| McpUnavailable
			| PurgeInProgress
			| SessionInterrupted
			| RunnerInternalError
			| LayerGone
			| LayerPresent
			| UnconfirmedLayerVolume
			| Unknown(_) => RecoveryOwner::Environment,
		}
	}
}

/// A Runner dependency prevented the request from completing. A failure seen
/// after dispatch must reconcile the durable invocation before retry.
#[derive(Debug, thiserror::Error)]
#[error("{code}: {message}")]
pub struct PodOutage {
	pub code: ExecutionPodErrorCode,
	pub message: String,
	pub may_have_run: bool,
}

impl From<&str> for ExecutionPodErrorCode {
	fn from(value: &str) -> Self {
		match value {
			"termination_unconfirmed" => Self::TerminationUnconfirmed,
			"pod_unavailable" => Self::PodUnavailable,
			"stale_generation" => Self::StaleGeneration,
			"layer_gone" => Self::LayerGone,
			"layer_present" => Self::LayerPresent,
			"unconfirmed_layer_volume" => Self::UnconfirmedLayerVolume,
			"node_cache_full" => Self::NodeCacheFull,
			"space_base_staging" => Self::SpaceBaseStaging,
			"space_base_staging_stalled" => Self::SpaceBaseStagingStalled,
			"command_conflict" => Self::CommandConflict,
			"invalid_request" => Self::InvalidRequest,
			"timeout" => Self::Timeout,
			"interrupted" => Self::Interrupted,
			"queue_full" => Self::QueueFull,
			"admission_failed" => Self::AdmissionFailed,
			"admission_unverified" => Self::AdmissionUnverified,
			"capacity_mismatch" => Self::CapacityMismatch,
			"volume_unprovisionable" => Self::VolumeUnprovisionable,
			"change_log_unavailable" => Self::ChangeLogUnavailable,
			"command_not_found" => Self::CommandNotFound,
			"not_background" => Self::NotBackground,
			"pod_identity_missing" => Self::PodIdentityMissing,
			"pod_interrupted" => Self::PodInterrupted,
			"purge_unconfirmed" => Self::PurgeUnconfirmed,
			"purge_unsupported" => Self::PurgeUnsupported,
			"settings_mismatch" => Self::SettingsMismatch,
			"startup_failed" => Self::StartupFailed,
			"volume_attach_failed" => Self::VolumeAttachFailed,
			"volume_mount_failed" => Self::VolumeMountFailed,
			"image_missing" => Self::ImageMissing,
			"image_unauthorized" => Self::ImageUnauthorized,
			"image_pull" => Self::ImagePull,
			"crash_loop" => Self::CrashLoop,
			"unschedulable" => Self::Unschedulable,
			"node_lost" => Self::NodeLost,
			"startup_timeout" => Self::StartupTimeout,
			"stop_failed" => Self::StopFailed,
			"command_interrupted" => Self::CommandInterrupted,
			"request_rejected" => Self::RequestRejected,
			"runner_unavailable" => Self::RunnerUnavailable,
			"python_unavailable" => Self::PythonUnavailable,
			"session_reset" => Self::SessionReset,
			"invalid_path" => Self::InvalidPath,
			"preview_start_failed" => Self::PreviewStartFailed,
			"pod_process_limit" => Self::PodProcessLimit,
			"runner_disk_full" => Self::RunnerDiskFull,
			"wheel_disk_full" => Self::WheelDiskFull,
			"watcher_start_failed" => Self::WatcherStartFailed,
			"command_refused" => Self::CommandRefused,
			"file_not_found" => Self::FileNotFound,
			"invalid_file_request" => Self::InvalidFileRequest,
			"scratch_disk_full" => Self::ScratchDiskFull,
			"file_time_limit" => Self::FileTimeLimit,
			"file_io_unavailable" => Self::FileIoUnavailable,
			"runner_protocol_mismatch" => Self::RunnerProtocolMismatch,
			"file_protocol_mismatch" => Self::FileProtocolMismatch,
			"file_helper_failed" => Self::FileHelperFailed,
			"patch_receipt_unavailable" => Self::PatchReceiptUnavailable,
			"pod_updating" => Self::PodUpdating,
			"browser_busy" => Self::BrowserBusy,
			"browser_call_failed" => Self::BrowserCallFailed,
			"browser_not_started" => Self::BrowserNotStarted,
			"browser_start_failed" => Self::BrowserStartFailed,
			"browser_starting" => Self::BrowserStarting,
			"browser_state_failed" => Self::BrowserStateFailed,
			"browser_unavailable" => Self::BrowserUnavailable,
			"image_status_unavailable" => Self::ImageStatusUnavailable,
			"log_unavailable" => Self::LogUnavailable,
			"mcp_busy" => Self::McpBusy,
			"mcp_call_failed" => Self::McpCallFailed,
			"mcp_start_failed" => Self::McpStartFailed,
			"mcp_unavailable" => Self::McpUnavailable,
			"purge_in_progress" => Self::PurgeInProgress,
			"session_interrupted" => Self::SessionInterrupted,
			"python_result_invalid" => Self::PythonResultInvalid,
			"runner_internal_error" => Self::RunnerInternalError,
			other => Self::Unknown(other.into()),
		}
	}
}
impl std::fmt::Display for ExecutionPodErrorCode {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let value = match self {
			Self::TerminationUnconfirmed => "termination_unconfirmed",
			Self::PodUnavailable => "pod_unavailable",
			Self::StaleGeneration => "stale_generation",
			Self::LayerGone => "layer_gone",
			Self::LayerPresent => "layer_present",
			Self::UnconfirmedLayerVolume => "unconfirmed_layer_volume",
			Self::NodeCacheFull => "node_cache_full",
			Self::SpaceBaseStaging => "space_base_staging",
			Self::SpaceBaseStagingStalled => "space_base_staging_stalled",
			Self::CommandConflict => "command_conflict",
			Self::InvalidRequest => "invalid_request",
			Self::Timeout => "timeout",
			Self::Interrupted => "interrupted",
			Self::QueueFull => "queue_full",
			Self::AdmissionFailed => "admission_failed",
			Self::AdmissionUnverified => "admission_unverified",
			Self::CapacityMismatch => "capacity_mismatch",
			Self::VolumeUnprovisionable => "volume_unprovisionable",
			Self::ChangeLogUnavailable => "change_log_unavailable",
			Self::CommandNotFound => "command_not_found",
			Self::NotBackground => "not_background",
			Self::PodIdentityMissing => "pod_identity_missing",
			Self::PodInterrupted => "pod_interrupted",
			Self::PurgeUnconfirmed => "purge_unconfirmed",
			Self::PurgeUnsupported => "purge_unsupported",
			Self::SettingsMismatch => "settings_mismatch",
			Self::StartupFailed => "startup_failed",
			Self::VolumeAttachFailed => "volume_attach_failed",
			Self::VolumeMountFailed => "volume_mount_failed",
			Self::ImageMissing => "image_missing",
			Self::ImageUnauthorized => "image_unauthorized",
			Self::ImagePull => "image_pull",
			Self::CrashLoop => "crash_loop",
			Self::Unschedulable => "unschedulable",
			Self::NodeLost => "node_lost",
			Self::StartupTimeout => "startup_timeout",
			Self::StopFailed => "stop_failed",
			Self::CommandInterrupted => "command_interrupted",
			Self::RequestRejected => "request_rejected",
			Self::RunnerUnavailable => "runner_unavailable",
			Self::PythonUnavailable => "python_unavailable",
			Self::SessionReset => "session_reset",
			Self::InvalidPath => "invalid_path",
			Self::PreviewStartFailed => "preview_start_failed",
			Self::PodProcessLimit => "pod_process_limit",
			Self::RunnerDiskFull => "runner_disk_full",
			Self::WheelDiskFull => "wheel_disk_full",
			Self::WatcherStartFailed => "watcher_start_failed",
			Self::CommandRefused => "command_refused",
			Self::FileNotFound => "file_not_found",
			Self::InvalidFileRequest => "invalid_file_request",
			Self::ScratchDiskFull => "scratch_disk_full",
			Self::FileTimeLimit => "file_time_limit",
			Self::FileIoUnavailable => "file_io_unavailable",
			Self::RunnerProtocolMismatch => "runner_protocol_mismatch",
			Self::FileProtocolMismatch => "file_protocol_mismatch",
			Self::FileHelperFailed => "file_helper_failed",
			Self::PatchReceiptUnavailable => "patch_receipt_unavailable",
			Self::BrowserBusy => "browser_busy",
			Self::BrowserCallFailed => "browser_call_failed",
			Self::BrowserNotStarted => "browser_not_started",
			Self::BrowserStartFailed => "browser_start_failed",
			Self::BrowserStarting => "browser_starting",
			Self::BrowserStateFailed => "browser_state_failed",
			Self::BrowserUnavailable => "browser_unavailable",
			Self::ImageStatusUnavailable => "image_status_unavailable",
			Self::LogUnavailable => "log_unavailable",
			Self::McpBusy => "mcp_busy",
			Self::McpCallFailed => "mcp_call_failed",
			Self::McpStartFailed => "mcp_start_failed",
			Self::McpUnavailable => "mcp_unavailable",
			Self::PurgeInProgress => "purge_in_progress",
			Self::SessionInterrupted => "session_interrupted",
			Self::PythonResultInvalid => "python_result_invalid",
			Self::RunnerInternalError => "runner_internal_error",
			Self::PodUpdating => "pod_updating",
			Self::Unknown(value) => value,
		};
		f.write_str(value)
	}
}

/// The Runner call a refusal answered (#1428). Kept beside the code so a log
/// line names the route, Task and generations without reading Runner logs.
/// `Display` leaves it out: Tenants see only the code and message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunnerCall {
	pub route: String,
	pub status: u16,
	pub task_id: Option<String>,
	pub pod_id: Option<String>,
	pub pod_generation: Option<u64>,
	pub task_generation: Option<u64>,
	/// W3C trace id sent in `traceparent`, matching the Runner's log line.
	pub trace_id: Option<String>,
	/// The Runner's own refusal detail, such as the generations it compared.
	pub detail: Option<serde_json::Value>,
}

impl std::fmt::Display for RunnerCall {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "route={} status={}", self.route, self.status)?;
		if let Some(task) = &self.task_id {
			write!(f, " task={task}")?;
		}
		if let Some(pod) = &self.pod_id {
			write!(f, " pod={pod}")?;
		}
		if let Some(generation) = self.pod_generation {
			write!(f, " pod_generation={generation}")?;
		}
		if let Some(generation) = self.task_generation {
			write!(f, " task_generation={generation}")?;
		}
		if let Some(trace) = &self.trace_id {
			write!(f, " trace_id={trace}")?;
		}
		if let Some(detail) = &self.detail {
			write!(f, " detail={detail}")?;
		}
		Ok(())
	}
}

/// A Runner refusal that left the execution-pod port, still typed (#1428).
#[derive(Debug, thiserror::Error)]
#[error("{code}: {message}")]
pub struct RunnerRefusal {
	pub code: ExecutionPodErrorCode,
	pub message: String,
	pub call: Option<Box<RunnerCall>>,
}

impl RunnerRefusal {
	/// The code and Task, which stay the same while one row keeps failing.
	pub fn repeat_key(&self) -> String {
		match self.call.as_ref().and_then(|call| call.task_id.as_deref()) {
			Some(task) => format!("{} task={task}", self.code),
			None => self.code.to_string(),
		}
	}
}

impl From<ExecutionPodError> for crate::Error {
	fn from(error: ExecutionPodError) -> Self {
		match error {
			ExecutionPodError::Remote {
				code,
				message,
				call,
			} => Self::Runner(Box::new(RunnerRefusal {
				code,
				message,
				call,
			})),
			ExecutionPodError::Transport(error) => error,
		}
	}
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutionPodError {
	#[error("{code}: {message}")]
	Remote {
		code: ExecutionPodErrorCode,
		message: String,
		/// Set when the refusal came back over HTTP; local refusals have none.
		call: Option<Box<RunnerCall>>,
	},
	#[error("execution pod transport: {0}")]
	Transport(#[from] crate::Error),
}
/// Local transport deadline. The Runner may already have accepted the request.
#[derive(Debug, thiserror::Error)]
#[error("Runner route {route} did not answer within {seconds} seconds")]
pub struct RunnerTimeout {
	pub route: String,
	pub seconds: u64,
}

impl RunnerTimeout {
	pub const CODE: &str = "runner_timeout";
}

pub type Result<T> = std::result::Result<T, ExecutionPodError>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionPodSettings {
	/// Images the Deployment currently authorizes for this Tenant, including its default.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub fallback_images: Vec<String>,
	pub command_slots: u32,
	pub scratch_space_id: String,
	pub image: String,
	pub cpu: u32,
	/// Exact CPU quantity. Older Runner clients may send whole cores in `cpu`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub cpu_millis: Option<u32>,
	/// Size of a new Task Pod, resolved independently of this Space's limits.
	#[serde(skip)]
	pub task_capacity: Option<aidash_domain::scratch::execution_pod::PodCapacity>,
	/// How the Pod's requests start and the floor they may shrink to (#1503).
	/// The Runner falls back to the built-in values when an older server
	/// omits it.
	#[serde(default)]
	pub task_reservation: aidash_domain::scratch::execution_pod::TaskPodReservation,
	pub memory_bytes: u64,
	pub capacity_bytes: u64,
	pub docker_enabled: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tenant_id: Option<String>,
}

impl ExecutionPodSettings {
	pub fn capacity(&self) -> aidash_domain::scratch::execution_pod::PodCapacity {
		aidash_domain::scratch::execution_pod::PodCapacity {
			cpu_millis: self
				.cpu_millis
				.unwrap_or_else(|| self.cpu.saturating_mul(1000)),
			memory_bytes: self.memory_bytes,
			storage_bytes: self.capacity_bytes,
		}
	}

	/// Whether `other` describes the same Pod. `task_capacity` only sizes a Pod
	/// still to be placed: a context rebuilt without placing leaves it unset, so
	/// it is not part of the Pod's identity (#1483).
	pub fn same_pod(&self, other: &Self) -> bool {
		let unplaced = |settings: &Self| Self {
			task_capacity: None,
			..settings.clone()
		};
		unplaced(self) == unplaced(other)
	}

	pub fn use_task_placement(&mut self, placement: &crate::scratch::space_base::TaskPlacement) {
		self.use_task_capacity(placement.capacity);
		self.task_reservation = placement
			.reservation
			.unwrap_or_else(|| self.task_reservation.within(placement.capacity));
	}

	pub fn use_task_capacity(
		&mut self,
		capacity: aidash_domain::scratch::execution_pod::PodCapacity,
	) {
		self.cpu = capacity.cpu_millis.div_ceil(1000);
		self.cpu_millis = Some(capacity.cpu_millis);
		self.memory_bytes = capacity.memory_bytes;
		self.capacity_bytes = capacity.storage_bytes;
	}
}

/// Serializes to the Runner as is, and never appears in `Debug` output.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct EgressCredential(pub String);
impl std::fmt::Debug for EgressCredential {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("EgressCredential(..)")
	}
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PodReceipt {
	pub protocol: String,
	pub pod: String,
	pub claim: String,
	#[serde(default)]
	pub reset: bool,
	/// The persisted system tree was initialized from a different or unknown image.
	#[serde(default)]
	pub image_changed: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandRequest {
	pub operation_id: String,
	pub scratch_space_id: String,
	pub run_id: String,
	pub code: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub expected_session_id: Option<uuid::Uuid>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub cwd: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub timeout_seconds: Option<u32>,
	#[serde(default)]
	pub background: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub notify_on_exit: bool,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub proxy_credential: Option<EgressCredential>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CommandResult {
	pub operation_id: String,
	pub status: String,
	/// UID from the Runner journal at command admission.
	pub pod_uid: Option<String>,
	pub scratch_space_id: Option<String>,
	pub run_id: Option<String>,
	pub background: Option<bool>,
	pub outcome: Option<String>,
	pub exit_code: Option<i32>,
	/// Base64-encoded bytes, bounded by the Runner's output limit.
	pub stdout: Option<String>,
	pub stderr: Option<String>,
	pub truncated: Option<bool>,
	pub error_code: Option<String>,
	pub message: Option<String>,
	pub python_result: Option<Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub session_id: Option<uuid::Uuid>,
	pub left_running: Option<String>,
	pub stop_reason: Option<String>,
	/// Base64-encoded tail of the output, from both streams.
	pub output_tail: Option<String>,
	/// The Run's Python interpreter was started afresh for this cell (the Pod
	/// was replaced), so earlier variables are gone.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub session_replaced: Option<bool>,
	/// The Runner still owes a stop for this ended command: a `failed` result
	/// whose process may still run until the Pod stops it.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub stop_pending: Option<bool>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStopReason {
	RunCancelled,
	RunAuthorityRevoked,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BackgroundProcesses {
	pub processes: Vec<CommandResult>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PythonSession {
	pub operation_id: String,
	pub scratch_space_id: String,
	pub run_id: String,
	pub socket_path: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct ChangeLogChunk {
	pub data: String,
	pub next_offset: u64,
	pub eof: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PythonStartRequest {
	pub scratch_space_id: String,
	pub run_id: String,
	pub proxy_credential: Option<EgressCredential>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogRequest {
	pub operation_id: String,
	pub stream: String,
	pub offset: Option<u64>,
	pub limit: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogChunk {
	pub data: String,
	pub next_offset: u64,
	pub eof: bool,
	pub size: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileReadRequest {
	pub scratch_space_id: String,
	pub path: String,
	pub offset: Option<u64>,
	pub limit: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileChunk {
	pub data: String,
	pub size: u64,
	pub next_offset: u64,
	pub eof: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileSearchRequest {
	pub scratch_space_id: String,
	pub pattern: String,
	pub path: Option<String>,
	pub glob: Option<String>,
	pub regex: bool,
	pub max_results: u32,
	/// Continue after this line of this file, from an earlier slice.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub after: Option<SearchPosition>,
	/// How long this slice runs before it answers with what it found and `next`.
	pub seconds: u64,
}
/// A line of a file in the Runner's search order; the line is 1-based, and 0
/// stands before the file's first line.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchPosition {
	pub path: String,
	pub line: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileMatch {
	pub path: String,
	pub line: u64,
	pub text: String,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub truncated: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileSearchResult {
	pub matches: Vec<FileMatch>,
	pub truncated: bool,
	/// Where the next slice continues; absent once the search reached the end.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub next: Option<SearchPosition>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FilePatchRequest {
	pub scratch_space_id: String,
	pub run_id: String,
	pub claim_id: uuid::Uuid,
	/// Only the original admission can apply the patch. Retries reconcile its receipt.
	pub apply: bool,
	/// Require the Runner to independently validate a cleanup-only patch.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub delete_only: bool,
	pub patch: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FilePatchResult {
	pub changed: Vec<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileWriteRequest {
	pub scratch_space_id: String,
	pub run_id: String,
	pub path: String,
	pub data: String,
	pub offset: u64,
	#[serde(rename = "final")]
	pub final_chunk: bool,
	pub mode: Option<u32>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileWriteResult {
	pub size: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileManifestRequest {
	pub scratch_space_id: String,
	pub root: String,
	pub ignore_files: Vec<String>,
	pub exclude: Vec<String>,
	pub include: Vec<String>,
	/// Search asks for a bounded listing; saves need the complete inventory.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub max_files: Option<u32>,
	/// Drive pagination uses an empty first cursor, then the last returned path.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub after: Option<String>,
	/// A `root` that does not exist lists no files instead of failing, so a
	/// sync save can select a deleted path.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub missing_ok: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestFile {
	pub path: String,
	pub size: u64,
	pub sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileManifestResult {
	pub files: Vec<ManifestFile>,
	pub skipped_symlinks: Vec<String>,
	pub truncated: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewStartRequest {
	pub operation_id: String,
	pub scratch_space_id: String,
	pub run_id: String,
	pub code: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub cwd: Option<String>,
	pub port: u16,
	pub proxy_credential: Option<EgressCredential>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PreviewTarget {
	pub operation_id: String,
	pub address: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpStartRequest {
	pub operation_id: String,
	pub scratch_space_id: String,
	pub run_id: String,
	pub install: String,
	pub command: Vec<String>,
	pub env: std::collections::BTreeMap<String, String>,
	pub plugin_data: String,
	pub proxy_credential: Option<EgressCredential>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpSession {
	pub operation_id: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct McpCallRequest {
	pub operation_id: String,
	pub message: Value,
	pub timeout_seconds: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct McpCallResult {
	pub message: Value,
}

/// Starts the Run's Agent Browser (ADR 0163). Starting again for a Run that has a browser
/// answers with the one it has and loads nothing. Never printed: it holds the Run's browser
/// credential and a person's Saved Site Sign-in.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct BrowserStartRequest {
	/// The same for every start of one Run, so a repeated start finds the first.
	pub operation_id: String,
	pub scratch_space_id: String,
	pub run_id: String,
	/// The Run's browser Egress credential, never stored.
	pub proxy_credential: String,
	/// A Playwright storage state to load into the browser, or none.
	pub storage_state: Option<Value>,
}
impl std::fmt::Debug for BrowserStartRequest {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("BrowserStartRequest")
			.field("operation_id", &self.operation_id)
			.field("run_id", &self.run_id)
			.finish_non_exhaustive()
	}
}
/// Where a started browser's screen is served in its Pod.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserStarted {
	pub handover_port: u16,
	/// Routes the Pod's one screen port to this Run's browser; it opens nothing on its own.
	pub handover_token: String,
	#[serde(default)]
	pub display: String,
}
impl std::fmt::Debug for BrowserStarted {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("BrowserStarted")
			.field("handover_port", &self.handover_port)
			.finish_non_exhaustive()
	}
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BrowserCallRequest {
	pub run_id: String,
	/// A Playwright MCP tool name, one of `aidash_domain::browser::FORWARDED_TOOLS`.
	pub tool: String,
	pub arguments: Value,
}
/// The MCP `tools/call` result of a forwarded call.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct BrowserCallResult {
	#[serde(default)]
	pub content: Vec<Value>,
	#[serde(default)]
	pub is_error: bool,
}
/// The browser's Playwright storage state now. Never printed.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct BrowserState {
	pub storage_state: Value,
}
impl std::fmt::Debug for BrowserState {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("BrowserState(..)")
	}
}
/// What a stopped browser held: none when it had already ended. Never printed.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct BrowserStopped {
	#[serde(default)]
	pub storage_state: Option<Value>,
}
impl std::fmt::Debug for BrowserStopped {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("BrowserStopped(..)")
	}
}

/// The Runner's answer to refusing an operation id it may not have received.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandRefusal {
	/// True when the id was never accepted: a later submit of it is refused.
	pub refused: bool,
	/// The accepted command's status when it was not refused.
	#[serde(default)]
	pub status: Option<String>,
}

/// Calls are idempotent only where the Runner's operation ID contract says so;
/// an interrupted operation has an unknown outcome and must never be replayed.
#[async_trait]
pub trait ExecutionPodRuntime: Send + Sync {
	fn execution_fence(&self) -> Option<aidash_domain::scratch::execution_pod::ExecutionFence> {
		None
	}

	async fn ensure(
		&self,
		outside: &mut crate::OutsideTx,
		settings: &ExecutionPodSettings,
	) -> Result<PodReceipt>;
	/// One admission attempt for a durable operation that can yield its worker.
	async fn try_ensure(
		&self,
		outside: &mut crate::OutsideTx,
		settings: &ExecutionPodSettings,
	) -> Result<PodReceipt> {
		self.ensure(outside, settings).await
	}
	/// Whether the server saw the bound Pod run (#1731): `Ok(false)` while it
	/// is still starting. A replaced Pod answers `stale_generation`.
	async fn started(&self, _outside: &mut crate::OutsideTx) -> Result<bool> {
		Ok(true)
	}
	async fn execute(
		&self,
		outside: &mut crate::OutsideTx,
		request: &CommandRequest,
	) -> Result<CommandResult>;
	async fn result(
		&self,
		outside: &mut crate::OutsideTx,
		operation_id: &str,
	) -> Result<CommandResult>;
	/// Refuse an operation id before the Runner accepts it, so a delayed submit
	/// of it can never start (#745). Idempotent.
	async fn refuse_command(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation_id: &str,
		_scratch_space_id: &str,
		_run_id: &str,
	) -> Result<CommandRefusal> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime cannot refuse a command".into(),
		)))
	}
	async fn cancel_waiting(
		&self,
		outside: &mut crate::OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
	) -> Result<()>;
	/// Stop one foreground command; the Run's other commands keep running.
	async fn stop_command(
		&self,
		_outside: &mut crate::OutsideTx,
		_operation_id: &str,
	) -> Result<CommandResult> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime cannot stop one command".into(),
		)))
	}
	async fn backgrounds(
		&self,
		outside: &mut crate::OutsideTx,
		scratch_space_id: &str,
	) -> Result<BackgroundProcesses>;
	async fn stop_background(
		&self,
		outside: &mut crate::OutsideTx,
		operation_id: &str,
	) -> Result<CommandResult>;
	async fn python_start(
		&self,
		outside: &mut crate::OutsideTx,
		request: &PythonStartRequest,
	) -> Result<PythonSession>;
	async fn stop_run(
		&self,
		outside: &mut crate::OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
		reason: RunStopReason,
	) -> Result<Vec<String>>;
	async fn background_log(
		&self,
		outside: &mut crate::OutsideTx,
		request: &LogRequest,
	) -> Result<LogChunk>;
	async fn file_read(
		&self,
		outside: &mut crate::OutsideTx,
		request: &FileReadRequest,
	) -> Result<FileChunk>;
	async fn file_search(
		&self,
		outside: &mut crate::OutsideTx,
		request: &FileSearchRequest,
	) -> Result<FileSearchResult>;
	async fn file_patch(
		&self,
		outside: &mut crate::OutsideTx,
		request: &FilePatchRequest,
	) -> Result<FilePatchResult>;
	async fn file_write(
		&self,
		outside: &mut crate::OutsideTx,
		request: &FileWriteRequest,
	) -> Result<FileWriteResult>;
	async fn clear_thread(
		&self,
		_outside: &mut crate::OutsideTx,
		_settings: &ExecutionPodSettings,
		_thread: uuid::Uuid,
	) -> Result<()> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime cannot clear a Thread directory".into(),
		)))
	}
	async fn file_manifest(
		&self,
		outside: &mut crate::OutsideTx,
		request: &FileManifestRequest,
	) -> Result<FileManifestResult>;
	async fn preview_start(
		&self,
		outside: &mut crate::OutsideTx,
		request: &PreviewStartRequest,
	) -> Result<PreviewTarget>;
	async fn preview_stop(&self, outside: &mut crate::OutsideTx, operation_id: &str) -> Result<()>;
	async fn mcp_start(
		&self,
		outside: &mut crate::OutsideTx,
		request: &McpStartRequest,
	) -> Result<McpSession>;
	async fn mcp_call(
		&self,
		outside: &mut crate::OutsideTx,
		request: &McpCallRequest,
	) -> Result<McpCallResult>;
	async fn mcp_stop(&self, outside: &mut crate::OutsideTx, operation_id: &str) -> Result<()>;
	/// Stop every stdio MCP session the Runner holds for the Run in this Scratch Space,
	/// including one whose start the caller lost track of. Other Background processes of
	/// the Run keep running. Returns once each session ended.
	async fn mcp_stop_run(
		&self,
		_outside: &mut crate::OutsideTx,
		_scratch_space_id: &str,
		_run_id: &str,
	) -> Result<()> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime cannot stop a Run's MCP sessions".into(),
		)))
	}
	/// Start the Run's Agent Browser, or find the one it has (ADR 0163).
	async fn browser_start(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &BrowserStartRequest,
	) -> Result<BrowserStarted> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime has no Agent Browser".into(),
		)))
	}
	/// The Pod IP address of the Run's Agent Browser, as the Runner of that Scratch
	/// Space's Pod answers it; an error when the Run has no browser there. The Preview
	/// gateway connects to it for a Browser Handover screen.
	async fn browser_address(
		&self,
		_outside: &mut crate::OutsideTx,
		_scratch_space_id: &str,
		_run_id: &str,
	) -> Result<String> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime has no Agent Browser".into(),
		)))
	}
	/// Forward one Playwright MCP tool call to the Run's browser.
	async fn browser_call(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &BrowserCallRequest,
	) -> Result<BrowserCallResult> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime has no Agent Browser".into(),
		)))
	}
	/// The browser's storage state now; the browser keeps running.
	async fn browser_state(
		&self,
		_outside: &mut crate::OutsideTx,
		_run_id: &str,
	) -> Result<BrowserState> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime has no Agent Browser".into(),
		)))
	}
	/// Stop the Run's browser and return its final storage state, if it had one.
	async fn browser_stop(
		&self,
		_outside: &mut crate::OutsideTx,
		_run_id: &str,
	) -> Result<BrowserStopped> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime has no Agent Browser".into(),
		)))
	}
	async fn python_cell(
		&self,
		outside: &mut crate::OutsideTx,
		request: &CommandRequest,
	) -> Result<CommandResult>;
	async fn python_stop(
		&self,
		outside: &mut crate::OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
	) -> Result<()>;
	async fn change_log(
		&self,
		outside: &mut crate::OutsideTx,
		scratch_space_id: &str,
		offset: u64,
		limit: u32,
	) -> Result<ChangeLogChunk>;
	async fn viewer_heartbeat(
		&self,
		outside: &mut crate::OutsideTx,
		scratch_space_id: &str,
		viewer_id: &str,
	) -> Result<()>;
	async fn stop(&self, outside: &mut crate::OutsideTx, scratch_space_id: &str) -> Result<()>;
	async fn delete(&self, outside: &mut crate::OutsideTx, scratch_space_id: &str) -> Result<()>;
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn pod_receipt_preserves_image_change_and_defaults_for_older_runners() {
		for (wire, expected) in [
			(
				r#"{"protocol":"aidash-runner/2","pod":"p","claim":"c","image_changed":true}"#,
				true,
			),
			(
				r#"{"protocol":"aidash-runner/2","pod":"p","claim":"c"}"#,
				false,
			),
		] {
			let receipt: PodReceipt = serde_json::from_str(wire).unwrap();
			assert_eq!(receipt.image_changed, expected);
		}
	}
	#[test]
	fn remote_error_codes_preserve_known_and_future_values() {
		assert_eq!(
			ExecutionPodErrorCode::from("termination_unconfirmed"),
			ExecutionPodErrorCode::TerminationUnconfirmed
		);
		for (wire, expected) in [
			(
				"python_unavailable",
				ExecutionPodErrorCode::PythonUnavailable,
			),
			("invalid_path", ExecutionPodErrorCode::InvalidPath),
			(
				"preview_start_failed",
				ExecutionPodErrorCode::PreviewStartFailed,
			),
			("pod_process_limit", ExecutionPodErrorCode::PodProcessLimit),
			("runner_disk_full", ExecutionPodErrorCode::RunnerDiskFull),
			("wheel_disk_full", ExecutionPodErrorCode::WheelDiskFull),
			(
				"watcher_start_failed",
				ExecutionPodErrorCode::WatcherStartFailed,
			),
			("command_refused", ExecutionPodErrorCode::CommandRefused),
			("layer_gone", ExecutionPodErrorCode::LayerGone),
			("layer_present", ExecutionPodErrorCode::LayerPresent),
			(
				"unconfirmed_layer_volume",
				ExecutionPodErrorCode::UnconfirmedLayerVolume,
			),
		] {
			let code = ExecutionPodErrorCode::from(wire);
			assert_eq!(code, expected);
			assert_eq!(code.to_string(), wire);
		}
		assert_eq!(
			ExecutionPodErrorCode::from("future_code"),
			ExecutionPodErrorCode::Unknown("future_code".into())
		);
	}
	#[test]
	fn command_result_carries_adopted_background_operation() {
		let result: CommandResult = serde_json::from_value(serde_json::json!({
			"operation_id":"op", "status":"completed", "left_running":"op.left"
		}))
		.unwrap();
		assert_eq!(result.left_running.as_deref(), Some("op.left"));
		assert_eq!(
			serde_json::to_value(result).unwrap()["left_running"],
			"op.left"
		);
	}
	#[test]
	fn interrupted_command_preserves_unknown_outcome_and_binary_output() {
		let result: CommandResult = serde_json::from_str(r#"{"operation_id":"op","status":"interrupted","outcome":"unknown","stdout":"AP8=","error_code":"command_interrupted","message":"node died"}"#).unwrap();
		assert_eq!(result.outcome.as_deref(), Some("unknown"));
		assert_eq!(result.stdout.as_deref(), Some("AP8="));
		assert_eq!(result.error_code.as_deref(), Some("command_interrupted"));
	}
}

#[cfg(test)]
mod egress_credential_tests {
	use super::{EgressCredential, ExecutionPodErrorCode};

	#[test]
	fn it_reaches_the_runner_but_not_a_debug_line() {
		let credential = EgressCredential("canary".into());
		assert_eq!(serde_json::to_string(&credential).unwrap(), r#""canary""#);
		assert!(!format!("{credential:?}").contains("canary"));
	}

	#[test]
	fn process_credential_uses_the_wire_name_and_is_redacted() {
		let request = super::PythonStartRequest {
			scratch_space_id: "s".into(),
			run_id: "r".into(),
			proxy_credential: Some(EgressCredential("canary".into())),
		};
		let value = serde_json::to_value(&request).unwrap();
		assert_eq!(value["proxy_credential"], "canary");
		assert!(!format!("{request:?}").contains("canary"));
	}

	#[test]
	fn every_literal_runner_error_code_is_known() {
		let sources = [
			(
				"control.py",
				include_str!("../../../../../runner/control.py"),
			),
			(
				"execution_pod.py",
				include_str!("../../../../../runner/execution_pod.py"),
			),
			(
				"files_v2.py",
				include_str!("../../../../../runner/files_v2.py"),
			),
			(
				"mcp_session.py",
				include_str!("../../../../../runner/mcp_session.py"),
			),
			(
				"sandbox_v2.py",
				include_str!("../../../../../runner/sandbox_v2.py"),
			),
			(
				"system_changes.py",
				include_str!("../../../../../runner/system_changes.py"),
			),
		];
		let pattern = regex::Regex::new(r"ExecutionPodError\(\s*'([a-z_]+)'").unwrap();
		let mut missing = Vec::new();
		for (name, source) in sources {
			for capture in pattern.captures_iter(source) {
				let code = &capture[1];
				if matches!(
					ExecutionPodErrorCode::from(code),
					ExecutionPodErrorCode::Unknown(_)
				) {
					missing.push(format!("{name}: {code}"));
				}
			}
		}
		assert!(
			missing.is_empty(),
			"Runner error codes missing from ExecutionPodErrorCode: {missing:?}"
		);
	}
}
