//! Shared Runner wire contracts (ADR 0236).
mod error;
pub use error::ExecutionPodErrorCode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
/// Serializes to the Runner as is, and never appears in `Debug` output.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct EgressCredential(pub String);
impl std::fmt::Debug for EgressCredential {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("EgressCredential(..)")
	}
}
fn is_zero(count: &u64) -> bool {
	*count == 0
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PodReceipt {
	pub protocol: String,
	pub pod: String,
	pub claim: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub pod_uid: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub node: Option<String>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub reused: bool,
	#[serde(default)]
	pub reset: bool,
	/// The persisted system tree was initialized from a different or unknown image.
	#[serde(default)]
	pub image_changed: bool,
	/// The UID of the Scratch Space volume's claim. A volume that was
	/// recreated or restored has another one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub claim_uid: Option<String>,
	/// The Thread wipes this volume has had. A wipe removes files from the
	/// volume and keeps its claim.
	#[serde(default, skip_serializing_if = "is_zero")]
	pub clears: u64,
}
/// The object representation fails closed on a Runner expecting a shell
/// string. No optional flag can turn an isolated command into an ordinary one.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged, deny_unknown_fields)]
pub enum CommandCode {
	Script(String),
	Tests { isolated_tests: TestSuite },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TestSuite {
	Cargo,
	Unittest,
}

impl TestSuite {
	pub const ALL: [Self; 2] = [Self::Cargo, Self::Unittest];
	pub fn command(self) -> &'static str {
		match self {
			Self::Cargo => "cargo test --offline --locked",
			Self::Unittest => "python3 -I -m unittest discover",
		}
	}
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandRequest {
	pub operation_id: String,
	pub scratch_space_id: String,
	pub run_id: String,
	pub code: CommandCode,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub expected_session_id: Option<uuid::Uuid>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub cwd: Option<String>,
	/// The Duty also owns this Thread directory for Fold notifications.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub duty_thread_id: Option<uuid::Uuid>,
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
	/// Elapsed execution from the authenticated isolated-test receipt.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub active_ms: Option<u64>,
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
	/// Apply the patch when the volume holds no receipt of this claim.
	pub apply: bool,
	/// The volume the patch was claimed for, with `clears`. The Runner answers
	/// `layer_gone` for any other, so a receipt is never looked for on a new or
	/// wiped volume.
	pub claim_uid: String,
	#[serde(default, skip_serializing_if = "is_zero")]
	pub clears: u64,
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

pub mod app_pod;
pub mod canonical;
pub mod control;
pub mod isolated;
pub mod job;
pub use isolated::*;
pub mod script;
pub mod task;
pub mod version;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod investigation_tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn isolated_suites_never_deserialize_as_legacy_shell_code() {
		let mut request =
			json!({"operation_id":"o","scratch_space_id":"s","run_id":"r","code":"echo ok"});
		let mut command: CommandRequest = serde_json::from_value(request.clone()).unwrap();
		assert_eq!(command.code, CommandCode::Script("echo ok".into()));
		command.code = CommandCode::Tests {
			isolated_tests: TestSuite::Cargo,
		};
		let wire = serde_json::to_value(&command).unwrap();
		assert_eq!(wire["code"], json!({"isolated_tests":"cargo"}));
		assert!(serde_json::from_value::<String>(wire["code"].clone()).is_err());
		assert_eq!(
			serde_json::from_value::<CommandRequest>(wire).unwrap(),
			command
		);
		request["code"] = json!({"isolated_tests":"cargo","args":["repair"]});
		assert!(serde_json::from_value::<CommandRequest>(request.clone()).is_err());
		request["code"] = json!({"isolated_tests":"unknown"});
		assert!(serde_json::from_value::<CommandRequest>(request).is_err());
	}
}
