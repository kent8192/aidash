//! Runtime boundary for a running Task's fenced Execution Pod.
use aidash_domain::capabilities::faults::RunnerAnswer;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use aidash_runner_protocol::*;
/// What a Runner refusal is worth waiting for (#2188, amending ADR 0129).
/// Every code has a class of its own: a new one does not compile until it is
/// given one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitClass {
	/// A definite answer: the Agent reads its typed fault and nothing waits.
	Agent(RunnerAnswer),
	/// The cause ends without anyone acting: the bounded retries, then the
	/// Outage Wait of up to 24 hours.
	EndsByItself,
	/// Only a person can end the cause: the bounded retries, then the person
	/// is told that an operator is needed.
	NeedsPerson,
	/// A code this server does not know. It waits like `NeedsPerson`.
	Unknown,
}

impl WaitClass {
	/// Whether waiting cannot end the refusal: only a person can, or nothing is
	/// known about it.
	pub fn needs_person(self) -> bool {
		match self {
			Self::NeedsPerson | Self::Unknown => true,
			Self::Agent(_) | Self::EndsByItself => false,
		}
	}
}

pub trait ExecutionPodErrorRecovery {
	fn wait_class(&self) -> WaitClass;
}
impl ExecutionPodErrorRecovery for ExecutionPodErrorCode {
	fn wait_class(&self) -> WaitClass {
		use ExecutionPodErrorCode::*;
		match self {
			InvalidPath => WaitClass::Agent(RunnerAnswer::InvalidPath),
			FileNotFound => WaitClass::Agent(RunnerAnswer::FileNotFound),
			// The Runner refused a request over its size limit before anything
			// ran, and the same request never fits.
			InvalidRequest | RequestRejected | InvalidFileRequest | RequestTooLarge => {
				WaitClass::Agent(RunnerAnswer::InvalidRequest)
			}
			ScratchDiskFull => WaitClass::Agent(RunnerAnswer::ScratchDiskFull),
			CommandConflict => WaitClass::Agent(RunnerAnswer::CommandConflict),
			CommandNotFound => WaitClass::Agent(RunnerAnswer::CommandNotFound),
			NotBackground => WaitClass::Agent(RunnerAnswer::NotBackground),
			CommandRefused => WaitClass::Agent(RunnerAnswer::CommandRefused),
			PodProcessLimit => WaitClass::Agent(RunnerAnswer::PodProcessLimit),
			PythonUnavailable => WaitClass::Agent(RunnerAnswer::PythonUnavailable),
			BrowserNotStarted => WaitClass::Agent(RunnerAnswer::BrowserNotStarted),
			PythonResultInvalid => WaitClass::Agent(RunnerAnswer::PythonResultInvalid),
			FileHelperFailed => WaitClass::Agent(RunnerAnswer::FileHelperFailed),
			PatchReceiptUnavailable => WaitClass::Agent(RunnerAnswer::PatchReceiptUnavailable),
			PatchReceiptIncomplete => WaitClass::Agent(RunnerAnswer::PatchReceiptIncomplete),

			ImageMissing
			| ImageUnauthorized
			| CrashLoop
			| RunnerProtocolMismatch
			| FileProtocolMismatch
			| SettingsMismatch
			| CapacityMismatch
			| VolumeUnprovisionable
			| PurgeUnsupported
			// Another version serves this route, or the Runner's record of the
			// work is missing or differs from what the server sends. Callers
			// that can settle such work do so from the code first; what the
			// short retries leave does not change by waiting (#2197).
			| RouteNotFound
			| OperationNotFound
			| OperationConflict
			| InputChanged => WaitClass::NeedsPerson,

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
			| ImagePull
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
			| UnconfirmedLayerVolume => WaitClass::EndsByItself,

			Unknown(_) => WaitClass::Unknown,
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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct ChangeLogChunk {
	pub data: String,
	pub next_offset: u64,
	pub eof: bool,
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
	/// Starts a Script tool command in the bound Task Pod, or answers how the one
	/// with this operation ID is doing (#1657).
	async fn script_run(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &script::ScriptRun,
	) -> Result<script::ScriptReceipt> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime cannot run Script tools".into(),
		)))
	}
	/// Ends a Script tool command. The receipt confirms that no process is left.
	async fn script_stop(
		&self,
		_outside: &mut crate::OutsideTx,
		_request: &script::ScriptStop,
	) -> Result<script::ScriptReceipt> {
		Err(ExecutionPodError::Transport(crate::Error::Unavailable(
			"this runtime cannot stop Script tools".into(),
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
	fn a_coded_refusal_waits_only_as_long_as_its_cause_can_end() {
		use ExecutionPodErrorCode as Code;
		assert_eq!(
			Code::RequestTooLarge.wait_class(),
			WaitClass::Agent(RunnerAnswer::InvalidRequest)
		);
		for code in [
			Code::RouteNotFound,
			Code::OperationNotFound,
			Code::OperationConflict,
			Code::InputChanged,
		] {
			assert_eq!(code.wait_class(), WaitClass::NeedsPerson, "{code}");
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
			(
				"operation_not_found",
				ExecutionPodErrorCode::OperationNotFound,
			),
			(
				"operation_conflict",
				ExecutionPodErrorCode::OperationConflict,
			),
			("input_changed", ExecutionPodErrorCode::InputChanged),
			("request_too_large", ExecutionPodErrorCode::RequestTooLarge),
			("route_not_found", ExecutionPodErrorCode::RouteNotFound),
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
	fn runner_refusal_codes_round_trip_through_the_protocol() {
		let source =
			include_str!("../../../../../runner/crates/aidash-runner/src/execution_pod.rs");
		let pattern = regex::Regex::new(r#"\bfail\(\s*"([a-z_0-9]+)""#).unwrap();
		let mut codes = pattern.captures_iter(source).peekable();
		assert!(codes.peek().is_some());
		for capture in codes {
			let wire = &capture[1];
			let code = ExecutionPodErrorCode::from(wire);
			assert!(!matches!(code, ExecutionPodErrorCode::Unknown(_)), "{wire}");
			assert_eq!(code.as_str(), wire);
		}
	}
}
