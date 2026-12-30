use super::*;
use crate::ports::capabilities::execution_pod::{
	BackgroundProcesses, ChangeLogChunk, CommandRefusal, EgressCredential, ExecutionPodRuntime,
	ExecutionPodSettings, FileChunk, FileManifestRequest, FileManifestResult, FilePatchRequest,
	FilePatchResult, FileReadRequest, FileSearchRequest, FileSearchResult, FileWriteRequest,
	FileWriteResult, LogChunk, LogRequest, ManifestFile, McpCallRequest, McpCallResult, McpSession,
	McpStartRequest, PodReceipt, PreviewStartRequest, PreviewTarget, PythonSession,
	PythonStartRequest, Result as PodResult,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::capabilities::operations::OperationState;
use std::{
	collections::VecDeque,
	sync::{Arc, Mutex},
};

/// Records every Runner call and answers submits and results from queues.
#[derive(Default)]
pub(crate) struct Runtime {
	pub(crate) calls: Mutex<Vec<String>>,
	pub(crate) requests: Mutex<Vec<CommandRequest>>,
	pub(crate) replies: Mutex<VecDeque<PodResult<CommandResult>>>,
	pub(crate) ensure_error: Mutex<Option<ExecutionPodError>>,
	/// Scratch Space files by path, which file reads, writes and manifests use.
	pub(crate) files: Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
	/// Empty directories exist even though no file path has their prefix.
	pub(crate) empty_directories: std::collections::BTreeSet<String>,
	/// Answers the next file call with `pod_unavailable` this many times.
	pub(crate) unavailable: Mutex<u32>,
	/// Answers the next file call with `file_helper_failed`: the exec failed on a running Pod.
	pub(crate) helper_failed: Mutex<bool>,
	/// Answers the next file call with `stale_generation` this many times: the Runner
	/// holds an older placement than the one the call names (#1376).
	pub(crate) stale: Mutex<u32>,
	pub(crate) writes: Mutex<Vec<FileWriteRequest>>,
	pub(crate) manifests: Mutex<Vec<FileManifestRequest>>,
	pub(crate) directories: Mutex<std::collections::BTreeSet<String>>,
	pub(crate) search: Mutex<Option<FileSearchResult>>,
	pub(crate) searches: Mutex<Vec<FileSearchRequest>>,
	pub(crate) patches: Mutex<Vec<FilePatchRequest>>,
	/// Answers the next patch call with this Runner code, as the helper would.
	pub(crate) patch_refusal: Mutex<Option<&'static str>>,
	/// Answers the next write call with this Runner code, as the helper would.
	pub(crate) write_refusal: Mutex<Option<&'static str>>,
	pub(crate) processes: Mutex<Vec<CommandResult>>,
	pub(crate) logs: Mutex<Vec<LogRequest>>,
	pub(crate) stopped: Mutex<Vec<String>>,
	pub(crate) previews: Mutex<Vec<PreviewStartRequest>>,
	/// The answer to a refusal; none answers with a transport error.
	pub(crate) refusal: Mutex<Option<CommandRefusal>>,
	pub(crate) fence: Mutex<Option<aidash_domain::scratch::execution_pod::ExecutionFence>>,
}
impl Runtime {
	pub(crate) fn reply(&self, reply: PodResult<CommandResult>) {
		self.replies.lock().unwrap().push_back(reply);
	}
	fn next(&self) -> PodResult<CommandResult> {
		self.replies
			.lock()
			.unwrap()
			.pop_front()
			.expect("an answer for this Runner call")
	}
	fn call(&self, name: &str) {
		self.calls.lock().unwrap().push(name.into());
	}
	pub(crate) fn calls(&self) -> Vec<String> {
		self.calls.lock().unwrap().clone()
	}
	fn available(&self) -> PodResult<()> {
		if std::mem::take(&mut *self.helper_failed.lock().unwrap()) {
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::from("file_helper_failed"),
				message: "File helper failed; the call may have taken effect".into(),
				call: None,
			});
		}
		let mut stale = self.stale.lock().unwrap();
		if *stale > 0 {
			*stale -= 1;
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::StaleGeneration,
				message: "Task Pod placement has changed".into(),
				call: None,
			});
		}
		drop(stale);
		let mut left = self.unavailable.lock().unwrap();
		if *left > 0 {
			*left -= 1;
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::PodUnavailable,
				message: "Execution Pod is not running".into(),
				call: None,
			});
		}
		Ok(())
	}
	pub(crate) fn file(&self, path: &str, bytes: &[u8]) {
		self.files
			.lock()
			.unwrap()
			.insert(path.into(), bytes.to_vec());
	}
}
#[async_trait::async_trait]
impl ExecutionPodRuntime for Runtime {
	fn execution_fence(&self) -> Option<aidash_domain::scratch::execution_pod::ExecutionFence> {
		*self.fence.lock().unwrap()
	}
	async fn ensure(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &ExecutionPodSettings,
	) -> PodResult<PodReceipt> {
		self.call("ensure");
		if let Some(error) = self.ensure_error.lock().unwrap().take() {
			return Err(error);
		}
		Ok(PodReceipt {
			protocol: "aidash-runner/2".into(),
			pod: "pod".into(),
			claim: "claim".into(),
			reset: false,
			image_changed: false,
			claim_uid: Some("volume-1".into()),
			clears: 0,
		})
	}
	async fn execute(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &CommandRequest,
	) -> PodResult<CommandResult> {
		self.call("execute");
		self.requests.lock().unwrap().push(request.clone());
		self.next()
	}
	async fn result(&self, _outside: &mut crate::OutsideTx, _: &str) -> PodResult<CommandResult> {
		self.call("result");
		self.next()
	}
	async fn refuse_command(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: &str,
		_: &str,
	) -> PodResult<CommandRefusal> {
		self.call("refuse_command");
		self.refusal.lock().unwrap().clone().ok_or_else(|| {
			ExecutionPodError::Transport(Error::upstream(
				crate::upstream::Service::Runner,
				"call Runner",
				"unreachable",
			))
		})
	}
	async fn cancel_waiting(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: &str,
	) -> PodResult<()> {
		self.call("cancel_waiting");
		Ok(())
	}
	async fn stop_command(
		&self,
		_outside: &mut crate::OutsideTx,
		operation_id: &str,
	) -> PodResult<CommandResult> {
		self.call("stop_command");
		let mut stopped = reply("stopped");
		stopped.operation_id = operation_id.into();
		Ok(stopped)
	}
	async fn backgrounds(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
	) -> PodResult<BackgroundProcesses> {
		self.call("backgrounds");
		self.available()?;
		Ok(BackgroundProcesses {
			processes: self.processes.lock().unwrap().clone(),
		})
	}
	async fn stop_background(
		&self,
		_outside: &mut crate::OutsideTx,
		operation_id: &str,
	) -> PodResult<CommandResult> {
		self.call("stop_background");
		self.stopped.lock().unwrap().push(operation_id.into());
		let mut stopped = reply("stopped");
		stopped.operation_id = operation_id.into();
		Ok(stopped)
	}
	async fn python_start(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &PythonStartRequest,
	) -> PodResult<PythonSession> {
		self.call("python_start");
		Ok(PythonSession {
			operation_id: "session".into(),
			scratch_space_id: request.scratch_space_id.clone(),
			run_id: request.run_id.clone(),
			socket_path: "/tmp/s".into(),
		})
	}
	async fn stop_run(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: &str,
		reason: crate::ports::capabilities::execution_pod::RunStopReason,
	) -> PodResult<Vec<String>> {
		match reason {
			crate::ports::capabilities::execution_pod::RunStopReason::RunCancelled => {
				self.call("run_cancelled")
			}
			crate::ports::capabilities::execution_pod::RunStopReason::RunAuthorityRevoked => {
				self.call("run_authority_revoked")
			}
		}
		Ok(vec![])
	}
	async fn background_log(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &LogRequest,
	) -> PodResult<LogChunk> {
		self.call("background_log");
		self.logs.lock().unwrap().push(request.clone());
		Ok(LogChunk {
			data: STANDARD.encode("log line\n"),
			next_offset: 9,
			eof: true,
			size: 9,
		})
	}
	async fn file_read(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FileReadRequest,
	) -> PodResult<FileChunk> {
		self.call("file_read");
		self.available()?;
		let files = self.files.lock().unwrap();
		let bytes = files
			.get(&request.path)
			.ok_or_else(|| ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::FileNotFound,
				message: "No such file".into(),
				call: None,
			})?;
		let start = (request.offset.unwrap_or(0) as usize).min(bytes.len());
		let end = bytes.len().min(start + request.limit as usize);
		Ok(FileChunk {
			data: STANDARD.encode(&bytes[start..end]),
			size: bytes.len() as u64,
			next_offset: end as u64,
			eof: end == bytes.len(),
		})
	}
	async fn file_search(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FileSearchRequest,
	) -> PodResult<FileSearchResult> {
		self.call("file_search");
		self.available()?;
		self.searches.lock().unwrap().push(request.clone());
		Ok(self
			.search
			.lock()
			.unwrap()
			.clone()
			.unwrap_or(FileSearchResult {
				matches: vec![],
				truncated: false,
				next: None,
			}))
	}
	async fn file_patch(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FilePatchRequest,
	) -> PodResult<FilePatchResult> {
		self.call("file_patch");
		self.available()?;
		self.patches.lock().unwrap().push(request.clone());
		if let Some(code) = self.patch_refusal.lock().unwrap().take() {
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::from(code),
				message: "the patch was not answered".into(),
				call: None,
			});
		}
		Ok(FilePatchResult {
			changed: vec!["a.txt".into()],
		})
	}
	async fn file_write(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FileWriteRequest,
	) -> PodResult<FileWriteResult> {
		self.call("file_write");
		self.available()?;
		if let Some(code) = self.write_refusal.lock().unwrap().take() {
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::from(code),
				message: "words".into(),
				call: None,
			});
		}
		self.writes.lock().unwrap().push(request.clone());
		let mut files = self.files.lock().unwrap();
		let file = files.entry(request.path.clone()).or_default();
		if request.offset == 0 {
			file.clear();
		}
		file.extend(STANDARD.decode(&request.data).unwrap());
		Ok(FileWriteResult {
			size: file.len() as u64,
		})
	}
	async fn file_manifest(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FileManifestRequest,
	) -> PodResult<FileManifestResult> {
		use sha2::Digest as _;
		self.call("file_manifest");
		self.available()?;
		self.manifests.lock().unwrap().push(request.clone());
		let files = self.files.lock().unwrap();
		// A missing root is a Runner error. A real empty directory returns
		// a successful manifest containing zero regular files.
		if !request.missing_ok
			&& request.root != "."
			&& !files.contains_key(&request.root)
			&& !files
				.keys()
				.any(|path| path.starts_with(&format!("{}/", request.root)))
			&& !self.directories.lock().unwrap().contains(&request.root)
		{
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::FileNotFound,
				message: "No such file".into(),
				call: None,
			});
		}
		let mut listed: Vec<ManifestFile> = files
			.iter()
			.filter(|(path, _)| {
				request.root == "."
					|| **path == request.root
					|| path.starts_with(&format!("{}/", request.root))
			})
			.map(|(path, bytes)| ManifestFile {
				path: path.clone(),
				size: bytes.len() as u64,
				sha256: format!("{:x}", sha2::Sha256::digest(bytes)),
			})
			.collect();
		if listed.is_empty()
			&& request.root != "."
			&& !request.missing_ok
			&& !self.empty_directories.contains(&request.root)
		{
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::FileNotFound,
				message: "No such file".into(),
				call: None,
			});
		}
		if let Some(after) = &request.after {
			listed.retain(|file| file.path > *after);
		}
		let truncated = request
			.max_files
			.is_some_and(|limit| listed.len() > limit as usize);
		if let Some(limit) = request.max_files {
			listed.truncate(limit as usize);
		}
		Ok(FileManifestResult {
			files: listed,
			skipped_symlinks: vec![],
			truncated,
		})
	}
	async fn preview_start(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &PreviewStartRequest,
	) -> PodResult<PreviewTarget> {
		self.call("preview_start");
		self.previews.lock().unwrap().push(request.clone());
		Ok(PreviewTarget {
			operation_id: request.operation_id.clone(),
			address: format!("10.0.0.7:{}", request.port),
		})
	}
	async fn preview_stop(
		&self,
		_outside: &mut crate::OutsideTx,
		operation_id: &str,
	) -> PodResult<()> {
		self.call("preview_stop");
		self.stopped.lock().unwrap().push(operation_id.into());
		Ok(())
	}
	async fn mcp_start(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &McpStartRequest,
	) -> PodResult<McpSession> {
		unimplemented!()
	}
	async fn mcp_call(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &McpCallRequest,
	) -> PodResult<McpCallResult> {
		unimplemented!()
	}
	async fn mcp_stop(&self, _outside: &mut crate::OutsideTx, _: &str) -> PodResult<()> {
		unimplemented!()
	}
	async fn python_cell(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &CommandRequest,
	) -> PodResult<CommandResult> {
		self.call("python_cell");
		self.requests.lock().unwrap().push(request.clone());
		self.next()
	}
	async fn python_stop(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: &str,
	) -> PodResult<()> {
		unimplemented!()
	}
	async fn change_log(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: u64,
		_: u32,
	) -> PodResult<ChangeLogChunk> {
		unimplemented!()
	}
	async fn viewer_heartbeat(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: &str,
	) -> PodResult<()> {
		unimplemented!()
	}
	async fn stop(&self, _outside: &mut crate::OutsideTx, _: &str) -> PodResult<()> {
		unimplemented!()
	}
	async fn delete(&self, _outside: &mut crate::OutsideTx, _: &str) -> PodResult<()> {
		unimplemented!()
	}
}

pub(crate) fn context(runtime: Arc<Runtime>) -> PodContext {
	PodContext {
		admission: None,
		runtime,
		settings: ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 8,
			scratch_space_id: "space".into(),
			image: "image".into(),
			cpu: 1,
			cpu_millis: None,
			task_capacity: None,
			task_reservation: Default::default(),
			memory_bytes: 1,
			capacity_bytes: 1,
			docker_enabled: false,
			tenant_id: Some("acme".into()),
		},
		credential: Some(EgressCredential("run-credential".into())),
		browser_credential: "browser-credential".into(),
	}
}

struct Repository {
	operation: Mutex<PodOperation>,
	runtime: Arc<Runtime>,
	saves: Mutex<Vec<(String, String)>>,
	/// Fails `context` like a revoked Run or a deleted Scratch Space.
	context_error: Mutex<Option<Error>>,
}
#[async_trait::async_trait]
impl PodOperationRepository for Repository {
	async fn pending(&self, _outside: &mut crate::OutsideTx) -> Result<Vec<Uuid>> {
		Ok(vec![self.operation.lock().unwrap().id])
	}
	async fn load(&self, _outside: &mut crate::OutsideTx, _: Uuid) -> Result<PodOperation> {
		Ok(self.operation.lock().unwrap().clone())
	}
	async fn context(&self, _: &mut crate::OutsideTx, _: &PodOperation) -> Result<PodContext> {
		if let Some(error) = self.context_error.lock().unwrap().take() {
			return Err(error);
		}
		Ok(context(self.runtime.clone()))
	}
	async fn save(
		&self,
		_: &mut crate::OutsideTx,
		_: Uuid,
		expected: OperationState,
		state: OperationState,
		result: &Value,
	) -> Result<bool> {
		let mut operation = self.operation.lock().unwrap();
		if operation.state != expected {
			return Ok(false);
		}
		self.saves
			.lock()
			.unwrap()
			.push((expected.as_str().into(), state.as_str().into()));
		operation.state = state;
		operation.result = result.clone();
		Ok(true)
	}
}

fn operation(kind: &str, state: &str) -> PodOperation {
	PodOperation {
		generation: 1,
		id: Uuid::from_u128(7),
		tenant: "acme".into(),
		run_id: Uuid::from_u128(9),
		kind: kind.into(),
		state: state.parse().unwrap(),
		input: json!({"command":"echo hi","seconds":60,"maximum_seconds":3600,"revision":4,
			"runtime":"pod","scratch_space_id":"space"}),
		result: json!({}),
		run_finished: false,
		run_cancelled: false,
		admission_disabled: false,
	}
}

fn repository(operation: PodOperation) -> (Repository, Arc<Runtime>) {
	let runtime = Arc::new(Runtime::default());
	(
		Repository {
			operation: Mutex::new(operation),
			runtime: runtime.clone(),
			saves: Mutex::default(),
			context_error: Mutex::default(),
		},
		runtime,
	)
}

pub(crate) fn reply(status: &str) -> CommandResult {
	CommandResult {
		operation_id: Uuid::from_u128(7).to_string(),
		status: status.into(),
		scratch_space_id: Some("space".into()),
		run_id: Some(Uuid::from_u128(9).to_string()),
		background: Some(false),
		outcome: None,
		exit_code: None,
		stdout: None,
		stderr: None,
		truncated: None,
		error_code: None,
		message: None,
		python_result: None,
		pod_uid: None,
		session_id: None,
		left_running: None,
		stop_reason: None,
		output_tail: None,
		session_replaced: None,
		stop_pending: None,
		active_ms: None,
	}
}

#[test]
fn a_command_at_its_limit_reports_the_timeout_that_keeps_the_scratch_space() {
	let operation = operation(SHELL, "running");
	let (state, result) = observe(&operation, &reply("timed_out"), 10.0);
	assert_eq!(state.as_str(), "failed");
	let error = &result["error"];
	assert_eq!(error["code"], "COMMAND_TIMED_OUT");
	assert_eq!(error["details"]["limit_seconds"], 60);
	assert_eq!(error["details"]["revision"], 4);
	assert!(
		error["message"]
			.as_str()
			.unwrap()
			.contains("The Scratch Space keeps what the command wrote")
	);
	// The Runner's own status and code stay internal.
	assert!(!result.to_string().contains("\"timeout\""));
	assert_eq!(result["runner_acknowledged"], true);
	assert_eq!(result["termination_confirmed"], true);
}

#[test]
fn a_finished_command_keeps_its_output_order_exit_code_and_left_process() {
	let operation = operation(SHELL, "running");
	let mut finished = reply("completed");
	finished.stdout = Some(STANDARD.encode("out"));
	finished.stderr = Some(STANDARD.encode("err\n"));
	finished.exit_code = Some(3);
	finished.left_running = Some(format!("{}.left", operation.id));
	let (state, result) = observe(&operation, &finished, 10.0);
	assert_eq!(state.as_str(), "completed");
	assert_eq!(
		STANDARD
			.decode(result["preview_bytes"].as_str().unwrap())
			.unwrap(),
		b"out\nerr\n"
	);
	assert_eq!(result["exit_code"], 3);
	assert_eq!(result["left_running"], format!("{}.left", operation.id));
	assert!(result["error"].is_null());
}

#[test]
fn a_running_command_shows_only_stdout_and_keeps_its_first_start() {
	let mut operation = operation(SHELL, "submitted");
	let mut running = reply("running");
	running.stdout = Some(STANDARD.encode("partial"));
	running.stderr = Some(STANDARD.encode("noise"));
	let (state, result) = observe(&operation, &running, 10.0);
	assert_eq!(state.as_str(), "running");
	assert_eq!(result["started_at"], 10.0);
	assert_eq!(
		STANDARD
			.decode(result["preview_bytes"].as_str().unwrap())
			.unwrap(),
		b"partial"
	);
	operation.result = result;
	let (_, later) = observe(&operation, &running, 20.0);
	assert_eq!(later["started_at"], 10.0);
	// The Runner could not read the output this time.
	running.stdout = None;
	let (_, unread) = observe(&operation, &running, 30.0);
	assert_eq!(unread["preview_bytes"], operation.result["preview_bytes"]);
}

#[test]
fn a_cell_that_raised_fails_with_its_traceback_as_output() {
	let operation = operation(PYTHON, "running");
	let mut cell = reply("completed");
	cell.exit_code = Some(0);
	cell.python_result =
		Some(json!({"status":"failed","stdout":"Traceback ...","truncated":false}));
	let (state, result) = observe(&operation, &cell, 1.0);
	assert_eq!(state.as_str(), "failed");
	assert_eq!(result["error"]["code"], "PYTHON_ERROR");
	assert_eq!(
		STANDARD
			.decode(result["preview_bytes"].as_str().unwrap())
			.unwrap(),
		b"Traceback ..."
	);
}

#[test]
fn a_cell_whose_interpreter_ended_fails_with_the_helpers_output() {
	let operation = operation(PYTHON, "running");
	let mut cell = reply("completed");
	cell.exit_code = Some(1);
	cell.stderr = Some(STANDARD.encode("EOFError: interpreter closed"));
	let (state, result) = observe(&operation, &cell, 1.0);
	assert_eq!(state.as_str(), "failed");
	assert_eq!(result["error"]["code"], "PYTHON_SESSION_ENDED");
	assert_eq!(
		STANDARD
			.decode(result["preview_bytes"].as_str().unwrap())
			.unwrap(),
		b"EOFError: interpreter closed"
	);
}

#[test]
fn a_cell_in_a_restarted_interpreter_says_so_first() {
	let operation = operation(PYTHON, "running");
	let mut cell = reply("completed");
	cell.exit_code = Some(0);
	cell.session_replaced = Some(true);
	cell.python_result = Some(json!({"status":"completed","stdout":"1\n","truncated":false}));
	let (state, result) = observe(&operation, &cell, 1.0);
	assert_eq!(state.as_str(), "completed");
	assert_eq!(result["session_reset"], true);
	let output = STANDARD
		.decode(result["preview_bytes"].as_str().unwrap())
		.unwrap();
	assert!(output.starts_with(b"Aidash notice [python_session_restarted]"));
	assert!(output.ends_with(b"1\n"));
}

#[test]
fn a_lost_command_is_uncertain_and_never_confirmed() {
	let (state, result) = observe(&operation(SHELL, "running"), &reply("interrupted"), 1.0);
	assert_eq!(state.as_str(), "uncertain");
	assert_eq!(result["termination_confirmed"], false);
	assert_eq!(result["error"]["code"], "EXECUTION_UNVERIFIED");
}

#[test]
fn a_failed_background_start_with_a_pending_stop_is_not_confirmed_ended() {
	let mut failed = reply("failed");
	failed.error_code = Some("watcher_start_failed".into());
	failed.stop_pending = Some(true);
	let (state, result) = observe(&operation(SHELL, "running"), &failed, 1.0);
	assert_eq!(state.as_str(), "failed");
	assert_eq!(result["termination_confirmed"], false);
	failed.stop_pending = Some(false);
	let (_, result) = observe(&operation(SHELL, "running"), &failed, 1.0);
	assert_eq!(result["termination_confirmed"], true);
}

async fn drive(repository: &dyn PodOperationRepository, id: Uuid) -> Result<()> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| super::drive(outside, repository, id).await,
	))
	.await
}

#[tokio::test]
async fn a_prepared_command_starts_the_pod_and_carries_the_run_credential() {
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	runtime.reply(Ok(reply("queued")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert_eq!(runtime.calls(), ["ensure", "execute"]);
	let request = runtime.requests.lock().unwrap()[0].clone();
	assert_eq!(request.operation_id, Uuid::from_u128(7).to_string());
	assert_eq!(request.run_id, Uuid::from_u128(9).to_string());
	assert_eq!(
		request.code,
		aidash_runner_protocol::CommandCode::Script("echo hi".into())
	);
	assert_eq!(request.timeout_seconds, Some(60));
	assert!(!request.background);
	assert_eq!(
		request.proxy_credential,
		Some(EgressCredential("run-credential".into()))
	);
	assert_eq!(
		*repository.saves.lock().unwrap(),
		[
			("prepared".to_owned(), "submitted".to_owned()),
			("submitted".to_owned(), "submitted".to_owned())
		]
	);
	let saved = repository.operation.lock().unwrap().clone();
	assert!(saved.result.get("dispatch_pending").is_none());
	assert!(!saved.result.to_string().contains("run-credential"));
}

#[tokio::test]
async fn node_cache_full_keeps_the_command_prepared_until_capacity_returns() {
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	*runtime.ensure_error.lock().unwrap() = Some(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::NodeCacheFull,
		message: "node cache full".into(),
		call: None,
	});
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	{
		let waiting = repository.operation.lock().unwrap();
		assert_eq!(waiting.state.as_str(), "prepared");
		assert_eq!(waiting.result["waiting_reason"], "node cache full");
	}
	assert!(runtime.requests.lock().unwrap().is_empty());
	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let active = repository.operation.lock().unwrap();
	assert_eq!(active.state.as_str(), "running");
	assert!(active.result.get("waiting_reason").is_none());
	assert_eq!(runtime.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_stale_placement_waits_for_a_new_pod_and_then_ends_the_command_unsent() {
	// #1376: a placement that stays stale must not keep the command waiting forever.
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	let stale = || ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::StaleGeneration,
		message: "Stopped Task Pod requires a new generation".into(),
		call: None,
	};
	*runtime.ensure_error.lock().unwrap() = Some(stale());
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let since = {
		let waiting = repository.operation.lock().unwrap();
		assert_eq!(waiting.state.as_str(), "prepared");
		waiting.result["placement_stale_since"].as_f64().unwrap()
	};
	repository.operation.lock().unwrap().result["placement_stale_since"] =
		json!(since - STALE_PLACEMENT_SECONDS);
	*runtime.ensure_error.lock().unwrap() = Some(stale());
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let ended = repository.operation.lock().unwrap();
	assert_eq!(ended.state.as_str(), "failed");
	assert_eq!(ended.result["error"]["code"], "TASK_POD_PLACEMENT_CHANGED");
	assert_eq!(ended.result["effects_may_have_occurred"], false);
	assert!(runtime.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn space_base_staging_waits_without_running_the_stale_placement_clock() {
	// #1424: a transfer that outlasts a lease must not eat the 600 s placement wait.
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	repository.operation.lock().unwrap().result = json!({"placement_stale_since": 1.0});
	*runtime.ensure_error.lock().unwrap() = Some(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::SpaceBaseStaging,
		message: "The Space Base is being sent to the Runner".into(),
		call: None,
	});
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	{
		let waiting = repository.operation.lock().unwrap();
		assert_eq!(waiting.state.as_str(), "prepared");
		assert_eq!(waiting.result["waiting_reason"], "Space Base staging");
		assert!(waiting.result.get("placement_stale_since").is_none());
	}
	assert!(runtime.requests.lock().unwrap().is_empty());
	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let active = repository.operation.lock().unwrap();
	assert_eq!(active.state.as_str(), "running");
	assert!(active.result.get("waiting_reason").is_none());
}

#[tokio::test]
async fn a_stalled_space_base_transfer_ends_the_command_unsent() {
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	*runtime.ensure_error.lock().unwrap() = Some(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::SpaceBaseStagingStalled,
		message: "no progress".into(),
		call: None,
	});
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let ended = repository.operation.lock().unwrap();
	assert_eq!(ended.state.as_str(), "failed");
	assert_eq!(ended.result["error"]["code"], "SPACE_BASE_STAGING_STALLED");
	assert_eq!(ended.result["effects_may_have_occurred"], false);
	assert!(runtime.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn admission_clears_what_the_command_waited_for() {
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	*runtime.ensure_error.lock().unwrap() = Some(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::NodeCacheFull,
		message: "node cache full".into(),
		call: None,
	});
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert!(
		repository.operation.lock().unwrap().result["waiting_reason"]
			.as_str()
			.is_some()
	);
	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let active = repository.operation.lock().unwrap();
	assert_eq!(active.state.as_str(), "running");
	assert!(active.result.get("waiting_reason").is_none());
}

#[tokio::test]
async fn a_full_queue_shows_its_reason_until_the_command_is_admitted() {
	// #1383: the Agent sees why the command waits.
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	let queue_full = |message: &str| {
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::QueueFull,
			message: message.into(),
			call: None,
		})
	};
	runtime.reply(queue_full("Scratch Space busy: 2/2 commands"));
	assert!(drive(&repository, Uuid::from_u128(7)).await.is_err());
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(
		saved.result["waiting_reason"],
		"Scratch Space busy: 2/2 commands"
	);
	// A changed reason is saved again.
	runtime.reply(queue_full("Scratch Space busy: 1/2 commands"));
	assert!(drive(&repository, saved.id).await.is_err());
	assert_eq!(
		repository.operation.lock().unwrap().result["waiting_reason"],
		"Scratch Space busy: 1/2 commands"
	);
	runtime.reply(Ok(reply("running")));
	drive(&repository, saved.id).await.unwrap();
	let active = repository.operation.lock().unwrap();
	assert_eq!(active.state.as_str(), "running");
	assert!(active.result.get("waiting_reason").is_none());
}

/// Only a command that was never sent ends here; the Runner still answers for
/// one it already holds (#2810).
#[rstest::rstest]
#[case::never_sent("prepared", "failed", 1)]
#[case::already_sent("submitted", "submitted", 0)]
#[tokio::test]
async fn a_refused_first_pod_ends_only_the_commands_that_wait_for_it(
	#[case] state: &str,
	#[case] ended: &str,
	#[case] saves: usize,
) {
	let (repository, runtime) = repository(operation(SHELL, state));
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			super::refuse_waiting(
				outside,
				&repository,
				vec![Uuid::from_u128(7)],
				ExecutionPodErrorCode::AdmissionFailed,
				"no capacity class",
			)
			.await
		},
	))
	.await
	.unwrap();
	let operation = repository.operation.lock().unwrap();
	assert_eq!(operation.state.as_str(), ended);
	assert_eq!(repository.saves.lock().unwrap().len(), saves);
	if saves == 1 {
		assert_eq!(operation.result["error"]["code"], "ADMISSION_FAILED");
		assert_eq!(operation.result["effects_may_have_occurred"], false);
	}
	assert!(runtime.calls().is_empty());
}

#[tokio::test]
async fn a_new_placement_within_the_wait_sends_the_command() {
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	*runtime.ensure_error.lock().unwrap() = Some(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::StaleGeneration,
		message: "Stopped Task Pod requires a new generation".into(),
		call: None,
	});
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let active = repository.operation.lock().unwrap();
	assert_eq!(active.state.as_str(), "running");
	assert!(active.result.get("placement_stale_since").is_none());
	assert_eq!(runtime.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_lost_submit_reply_is_resent_unchanged() {
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	runtime.reply(Err(ExecutionPodError::Transport(Error::upstream(
		crate::upstream::Service::Runner,
		"call Runner",
		"connection reset",
	))));
	assert!(drive(&repository, Uuid::from_u128(7)).await.is_err());
	assert_eq!(
		repository.operation.lock().unwrap().state.as_str(),
		"submitted"
	);
	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let requests = runtime.requests.lock().unwrap().clone();
	assert_eq!(requests.len(), 2);
	assert_eq!(requests[0], requests[1]);
	assert_eq!(
		repository.operation.lock().unwrap().state.as_str(),
		"running"
	);
}

#[tokio::test]
async fn a_full_queue_keeps_the_operation_available_for_retry() {
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	let queue_full = || {
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::QueueFull,
			message: "too many commands".into(),
			call: None,
		})
	};
	runtime.reply(queue_full());
	let Err(Error::Port(wait)) = drive(&repository, Uuid::from_u128(7)).await else {
		panic!("queue full should wait");
	};
	let first_wait = wait
		.downcast_ref::<crate::recovery::DependencyWait>()
		.unwrap();
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(saved.state.as_str(), "submitted");
	assert_eq!(saved.result["dispatch_pending"], true);
	assert_eq!(
		saved.result["admission_wait_since"],
		json!(first_wait.started_at.timestamp_millis() as f64 / 1000.0)
	);

	// Exercise a retry of a wait created much earlier, without relying on wall-clock timing.
	repository.operation.lock().unwrap().result["admission_wait_since"] = json!(1_700_000_000.0);
	runtime.reply(queue_full());
	let Err(Error::Port(wait)) = drive(&repository, saved.id).await else {
		panic!("a second refusal should still wait");
	};
	let retry = wait
		.downcast_ref::<crate::recovery::DependencyWait>()
		.unwrap();
	assert_eq!(retry.started_at.timestamp(), 1_700_000_000);
	runtime.reply(Ok(reply("running")));
	drive(&repository, saved.id).await.unwrap();
	assert_eq!(
		repository.operation.lock().unwrap().state.as_str(),
		"running"
	);
}

#[tokio::test]
async fn a_missing_pod_is_ensured_again_before_resubmitting_the_same_command() {
	let id = Uuid::from_u128(7);
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	runtime.reply(Err(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::PodUnavailable,
		message: "Pod not ready".into(),
		call: None,
	}));
	assert!(matches!(drive(&repository, id).await, Err(Error::Port(_))));
	assert_eq!(
		repository.operation.lock().unwrap().result["pod_admission_pending"],
		true
	);

	runtime.reply(Ok(reply("running")));
	drive(&repository, id).await.unwrap();
	assert_eq!(runtime.calls(), ["ensure", "execute", "ensure", "execute"]);
	let requests = runtime.requests.lock().unwrap();
	assert_eq!(requests[0], requests[1]);
	assert!(repository.operation.lock().unwrap().result["pod_admission_pending"].is_null());
}

#[tokio::test]
async fn a_pod_that_cannot_start_keeps_its_command_prepared() {
	let (repository, runtime) = repository(operation(SHELL, "prepared"));
	*runtime.ensure_error.lock().unwrap() = Some(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::StartupFailed,
		message: "image pull failed".into(),
		call: None,
	});
	assert!(matches!(
		drive(&repository, Uuid::from_u128(7)).await,
		Err(Error::Port(_))
	));
	assert_eq!(runtime.calls(), ["ensure"]);
	assert_eq!(
		repository.operation.lock().unwrap().state.as_str(),
		"prepared"
	);
}

#[tokio::test]
async fn a_python_cell_carries_the_run_credential_and_returns_its_session() {
	let (repository, runtime) = repository(operation(PYTHON, "prepared"));
	let session_id = Uuid::from_u128(12);
	let mut accepted = reply("queued");
	accepted.session_id = Some(session_id);
	runtime.reply(Ok(accepted));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert_eq!(runtime.calls(), ["ensure", "python_cell"]);
	let request = runtime.requests.lock().unwrap()[0].clone();
	assert_eq!(
		request.proxy_credential,
		Some(EgressCredential("run-credential".into()))
	);
	assert_eq!(request.run_id, Uuid::from_u128(9).to_string());
	assert_eq!(
		repository.operation.lock().unwrap().result["session_id"],
		json!(session_id)
	);
}

#[tokio::test]
async fn a_stale_python_cell_reports_reset_without_effects() {
	let mut operation = operation(PYTHON, "prepared");
	let expected = Uuid::from_u128(12);
	operation.input["expected_session_id"] = json!(expected);
	let (repository, runtime) = repository(operation);
	runtime.reply(Err(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::SessionReset,
		message: "Rebuild the Python session before retrying.".into(),
		call: None,
	}));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let saved = repository.operation.lock().unwrap();
	assert_eq!(saved.state.as_str(), "failed");
	assert_eq!(saved.result["error"]["code"], "SESSION_RESET");
	assert_eq!(saved.result["effects_may_have_occurred"], false);
	assert_eq!(saved.result["session_reset"], true);
	assert_eq!(
		serde_json::to_value(&runtime.requests.lock().unwrap()[0]).unwrap()["expected_session_id"],
		json!(expected)
	);
}

#[tokio::test]
async fn cancelling_stops_only_this_command_and_records_the_end() {
	let mut cancelling = operation(SHELL, "cancelling");
	cancelling.result = json!({"runner_acknowledged": true});
	let (repository, runtime) = repository(cancelling);
	runtime.reply(Ok(reply("stopped")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	// Not the Run-wide cancel: another command of the Run keeps running.
	assert_eq!(runtime.calls(), ["stop_command", "result"]);
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(saved.state.as_str(), "cancelled");
	assert_eq!(saved.result["termination_confirmed"], true);
}

#[tokio::test]
async fn a_cancelling_command_of_a_revoked_run_ends_uncertain_instead_of_retrying() {
	let (repository, runtime) = repository(operation(SHELL, "cancelling"));
	*repository.context_error.lock().unwrap() =
		Some(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert!(runtime.calls().is_empty());
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(saved.state.as_str(), "uncertain");
	assert_eq!(saved.result["termination_confirmed"], false);
	assert_eq!(saved.result["error"]["code"], "EXECUTION_UNVERIFIED");
}

#[tokio::test]
async fn a_finished_runs_command_stops_with_the_runs_foreground_work() {
	let mut running = operation(SHELL, "running");
	running.run_finished = true;
	let (repository, runtime) = repository(running);
	runtime.reply(Ok(reply("stopped")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert_eq!(runtime.calls(), ["cancel_waiting", "result"]);
}

#[rstest::rstest]
#[case::completed(false, vec!["result"])]
#[case::cancelled(true, vec!["run_cancelled", "result"])]
#[tokio::test]
async fn background_settlement_distinguishes_run_completion_and_cancellation(
	#[case] cancelled: bool,
	#[case] calls: Vec<&str>,
) {
	let mut running = operation(SHELL, "running");
	running.run_finished = true;
	running.run_cancelled = cancelled;
	running.input["background"] = json!(true);
	running.input["notify_on_exit"] = json!(true);
	let (repository, runtime) = repository(running);
	let status = if cancelled { "stopped" } else { "completed" };
	let mut result = reply(status);
	result.exit_code = Some(if cancelled { -9 } else { 0 });
	result.stop_reason = cancelled.then(|| "run_cancelled".to_owned());
	result.output_tail = Some(STANDARD.encode(format!("{}exit", "x".repeat(4096))));
	runtime.reply(Ok(result));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert_eq!(runtime.calls(), calls);
	let saved = repository.operation.lock().unwrap();
	let notice = &saved.result["background_exit"];
	assert_eq!(notice["status"], status);
	assert_eq!(notice["exit_code"], if cancelled { -9 } else { 0 });
	assert_eq!(
		notice["stop_reason"].as_str(),
		cancelled.then_some("run_cancelled")
	);
	assert_eq!(notice["output_tail"], format!("{}exit", "x".repeat(4092)));
}

#[tokio::test]
async fn a_command_still_running_while_cancelling_stays_cancelling() {
	let (repository, runtime) = repository(operation(SHELL, "cancelling"));
	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert_eq!(
		repository.operation.lock().unwrap().state.as_str(),
		"cancelling"
	);
}

/// A Run that ended reports RUN_NOT_ACTIVE even when admission is also off.
#[rstest::rstest]
#[case::run_finished(true, false, "RUN_NOT_ACTIVE")]
#[case::admission_disabled(false, true, "CAPABILITIES_DISABLED")]
#[case::run_finished_with_admission_off(true, true, "RUN_NOT_ACTIVE")]
#[tokio::test]
async fn a_prepared_command_is_cancelled_without_the_runner(
	#[case] run_finished: bool,
	#[case] admission_disabled: bool,
	#[case] code: &str,
) {
	let mut prepared = operation(SHELL, "prepared");
	prepared.run_finished = run_finished;
	prepared.admission_disabled = admission_disabled;
	let (repository, runtime) = repository(prepared);
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert!(runtime.calls().is_empty());
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(saved.state.as_str(), "cancelled");
	assert_eq!(saved.result["effects_may_have_occurred"], false);
	assert_eq!(saved.result["termination_confirmed"], true);
	assert_eq!(saved.result["error"]["code"], code);
}

/// The rollback contract: with admission off, reconciliation stops the
/// active command and never sends one that has not started.
#[tokio::test]
async fn disabled_admission_stops_a_running_command() {
	let mut running = operation(SHELL, "running");
	running.result = json!({"runner_acknowledged": true, "pod_status": "running"});
	running.admission_disabled = true;
	let (repository, runtime) = repository(running);
	runtime.reply(Ok(reply("stopped")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert_eq!(runtime.calls(), ["stop_command", "result"]);
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(saved.state.as_str(), "cancelled");
	assert_eq!(saved.result["termination_confirmed"], true);
}

#[tokio::test]
async fn disabled_admission_cancels_an_unsent_command_without_the_runner() {
	let mut prepared = operation(SHELL, "prepared");
	prepared.admission_disabled = true;
	let (repository, runtime) = repository(prepared);
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert!(runtime.calls().is_empty());
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(saved.state.as_str(), "cancelled");
	assert_eq!(saved.result["error"]["code"], "CAPABILITIES_DISABLED");
	assert_eq!(saved.result["effects_may_have_occurred"], false);
	assert_eq!(saved.result["termination_confirmed"], true);
}

#[tokio::test]
async fn a_finished_operation_is_left_alone() {
	let (repository, runtime) = repository(operation(SHELL, "completed"));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert!(runtime.calls().is_empty());
	assert!(repository.saves.lock().unwrap().is_empty());
}

fn unsent() -> (Repository, Arc<Runtime>) {
	let mut cancelling = operation(SHELL, "cancelling");
	cancelling.result = json!({"dispatch_pending": true, "runner_acknowledged": true});
	let (repository, runtime) = repository(cancelling);
	runtime.reply(Err(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::CommandNotFound,
		message: "unknown".into(),
		call: None,
	}));
	(repository, runtime)
}

#[rstest::rstest]
#[case::cancelling("cancelling", false)]
#[case::admission_disabled("submitted", true)]
#[tokio::test]
async fn a_cancelled_command_the_runner_refused_never_ran(
	#[case] state: &str,
	#[case] admission_disabled: bool,
) {
	let (repository, runtime) = unsent();
	{
		let mut operation = repository.operation.lock().unwrap();
		operation.state = state.parse().unwrap();
		operation.admission_disabled = admission_disabled;
	}
	*runtime.refusal.lock().unwrap() = Some(CommandRefusal {
		refused: true,
		status: None,
	});
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert_eq!(
		runtime.calls(),
		["stop_command", "result", "refuse_command"]
	);
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(saved.state.as_str(), "cancelled");
	assert_eq!(saved.result["termination_confirmed"], true);
	assert_eq!(saved.result["effects_may_have_occurred"], false);
	assert!(saved.result.get("dispatch_pending").is_none());
}

#[tokio::test]
async fn a_cancelled_command_the_runner_had_accepted_follows_its_state() {
	let (repository, runtime) = unsent();
	*runtime.refusal.lock().unwrap() = Some(CommandRefusal {
		refused: false,
		status: Some("running".into()),
	});
	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert_eq!(
		repository.operation.lock().unwrap().state.as_str(),
		"cancelling"
	);
	let (repository, runtime) = unsent();
	*runtime.refusal.lock().unwrap() = Some(CommandRefusal {
		refused: false,
		status: Some("stopped".into()),
	});
	runtime.reply(Ok(reply("stopped")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert_eq!(
		repository.operation.lock().unwrap().state.as_str(),
		"cancelled"
	);
}

#[tokio::test]
async fn a_cancelled_command_without_a_refusal_answer_stays_unproven() {
	let (repository, runtime) = unsent();
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	assert!(runtime.calls().contains(&"refuse_command".to_owned()));
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(saved.state.as_str(), "uncertain");
	assert_eq!(saved.result["termination_confirmed"], false);
	assert!(saved.result.get("runner_acknowledged").is_none());
	assert!(saved.result.get("dispatch_pending").is_none());
}

#[tokio::test]
async fn a_submit_of_a_refused_id_ends_cancelled_without_effects() {
	let mut pending = operation(SHELL, "submitted");
	pending.result = json!({"dispatch_pending": true});
	let (repository, runtime) = repository(pending);
	runtime.reply(Err(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::CommandRefused,
		message: "refused".into(),
		call: None,
	}));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(saved.state.as_str(), "cancelled");
	assert_eq!(saved.result["effects_may_have_occurred"], false);
}

/// #1822: a resend the Runner answers with `command_conflict` already reached
/// it, so its record decides; without one the outcome is unknown, never "no
/// effects".
#[tokio::test]
async fn a_conflicting_resend_follows_the_runners_record_or_ends_unverified() {
	for record in [
		Ok(reply("completed")),
		Err(ExecutionPodError::Transport(Error::upstream(
			crate::upstream::Service::Runner,
			"call Runner",
			"connection reset",
		))),
	] {
		let mut pending = operation(SHELL, "submitted");
		pending.result = json!({"dispatch_pending": true});
		let (repository, runtime) = repository(pending);
		runtime.reply(Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::CommandConflict,
			message: "Operation ID was already used for another command".into(),
			call: None,
		}));
		let readable = record.is_ok();
		runtime.reply(record);
		drive(&repository, Uuid::from_u128(7)).await.unwrap();
		assert_eq!(runtime.calls(), ["execute", "result"]);
		let saved = repository.operation.lock().unwrap().clone();
		assert!(saved.result.get("dispatch_pending").is_none());
		assert_ne!(saved.result["effects_may_have_occurred"], false);
		if readable {
			assert_eq!(saved.state, OperationState::Completed);
			assert_eq!(saved.result["pod_status"], "completed");
		} else {
			assert_eq!(saved.state, OperationState::Uncertain);
			assert_eq!(saved.result["termination_confirmed"], false);
			assert_eq!(saved.result["error"]["code"], "EXECUTION_UNVERIFIED");
		}
	}
}

/// #2233 item 4 / #1822: replaying an expired completed or failed shell/Python
/// identity returns `command_conflict` followed by `command_not_found` on the
/// receipt poll, so Server reconciliation must leave the operation unverified
/// (never "no effects" and never starting new work), while a pre-start refused
/// identity still resolves as cancelled without effects.
#[tokio::test]
async fn expired_executed_shell_and_python_replays_stay_unverified_while_refused_stays_no_effects()
{
	for (kind, expected_submit) in [(SHELL, "execute"), (PYTHON, "python_cell")] {
		let mut pending = operation(kind, "submitted");
		pending.result = json!({"dispatch_pending": true});
		let (repository, runtime) = repository(pending);
		runtime.reply(Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::CommandConflict,
			message: "Operation ID was already used".into(),
			call: None,
		}));
		runtime.reply(Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::CommandNotFound,
			message: "Command record expired".into(),
			call: None,
		}));
		drive(&repository, Uuid::from_u128(7)).await.unwrap();
		assert_eq!(runtime.calls(), [expected_submit, "result"]);
		let saved = repository.operation.lock().unwrap().clone();
		assert!(saved.result.get("dispatch_pending").is_none());
		assert_eq!(saved.state, OperationState::Uncertain);
		assert_eq!(saved.result["termination_confirmed"], false);
		assert_eq!(saved.result["effects_may_have_occurred"], true);
		assert_eq!(saved.result["error"]["code"], "EXECUTION_UNVERIFIED");
	}

	for (kind, expected_submit) in [(SHELL, "execute"), (PYTHON, "python_cell")] {
		let mut pending = operation(kind, "submitted");
		pending.result = json!({"dispatch_pending": true});
		let (repository, runtime) = repository(pending);
		runtime.reply(Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::CommandRefused,
			message: "refused before start".into(),
			call: None,
		}));
		drive(&repository, Uuid::from_u128(7)).await.unwrap();
		assert_eq!(runtime.calls(), [expected_submit]);
		let saved = repository.operation.lock().unwrap().clone();
		assert_eq!(saved.state, OperationState::Cancelled);
		assert_eq!(saved.result["termination_confirmed"], true);
		assert_eq!(saved.result["effects_may_have_occurred"], false);
	}
}

#[tokio::test]
async fn a_row_withdrawn_before_the_send_is_never_sent() {
	let mut pending = operation(SHELL, "submitted");
	pending.result = json!({"dispatch_pending": true});
	let (repository, runtime) = repository(pending.clone());
	repository.operation.lock().unwrap().state = OperationState::Cancelling;
	let context = context(runtime.clone());
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| submit(outside, &repository, &pending, &context, Dispatch::Resend).await,
	))
	.await
	.unwrap();
	assert!(runtime.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pre_dispatch_storage_hold_defers_once_and_resumes_without_replay() {
	let mut prepared = operation(SHELL, "prepared");
	prepared.state = OperationState::Prepared;
	let (repository, runtime) = repository(prepared);
	*repository.context_error.lock().unwrap() =
		Some(Error::TaskPodCapacityPending(crate::CapacityPending {
			reason: "node storage pressure".into(),
			waited_seconds: 65,
		}));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	{
		let waiting = repository.operation.lock().unwrap();
		assert_eq!(waiting.state.as_str(), "prepared");
		assert_eq!(waiting.result["waiting_reason"], "node storage pressure");
		assert!(runtime.requests.lock().unwrap().is_empty());
	}

	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	{
		let active = repository.operation.lock().unwrap();
		assert_eq!(active.state.as_str(), "running");
		assert!(active.result.get("waiting_reason").is_none());
		assert_eq!(runtime.requests.lock().unwrap().len(), 1);
	}
}

#[tokio::test]
async fn submitted_pre_dispatch_refusal_defers_and_clears_reason_on_dispatch() {
	let mut submitted = operation(SHELL, "submitted");
	submitted.result = json!({
		"dispatch_pending": true,
		"pod_admission_pending": true,
		"runner_acknowledged": true,
	});
	let (repository, runtime) = repository(submitted);
	*repository.context_error.lock().unwrap() =
		Some(Error::TaskPodCapacityPending(crate::CapacityPending {
			reason: "task layer ceiling reached".into(),
			waited_seconds: 90,
		}));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	{
		let waiting = repository.operation.lock().unwrap();
		assert_eq!(waiting.state.as_str(), "submitted");
		assert_eq!(waiting.result["dispatch_pending"], true);
		assert_eq!(waiting.result["pod_admission_pending"], true);
		assert_eq!(
			waiting.result["waiting_reason"],
			"task layer ceiling reached"
		);
		assert!(runtime.requests.lock().unwrap().is_empty());
	}

	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let active = repository.operation.lock().unwrap();
	assert_eq!(active.state.as_str(), "running");
	assert!(active.result.get("waiting_reason").is_none());
	assert_eq!(runtime.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn running_receipt_harvest_and_stop_continue_without_deferral() {
	let running = operation(SHELL, "running");
	let (repository, runtime) = repository(running);
	let mut finished = reply("completed");
	finished.exit_code = Some(0);
	runtime.reply(Ok(finished));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let saved = repository.operation.lock().unwrap().clone();
	assert_eq!(saved.state.as_str(), "completed");
}

#[rstest::rstest]
#[case::shell(SHELL)]
#[case::python(PYTHON)]
#[tokio::test]
async fn submit_stale_generation_returns_to_prepared_and_retries_on_new_placement(
	#[case] kind: &str,
) {
	use aidash_domain::scratch::execution_pod::ExecutionFence;
	use std::num::NonZeroU64;

	let (repository, runtime) = repository(operation(kind, "prepared"));
	*runtime.fence.lock().unwrap() = Some(ExecutionFence {
		pod_id: Uuid::from_u128(1),
		pod_generation: NonZeroU64::new(1).unwrap(),
		task_id: Uuid::from_u128(2),
		task_generation: NonZeroU64::new(1).unwrap(),
	});
	runtime.reply(Err(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::StaleGeneration,
		message: "Task Pod placement has changed".into(),
		call: None,
	}));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	{
		let waiting = repository.operation.lock().unwrap();
		assert_eq!(waiting.state.as_str(), "prepared");
		assert!(waiting.result["placement_stale_since"].as_f64().is_some());
		assert!(waiting.result.get("dispatch_pending").is_none());
		assert!(waiting.result.get("execution_fence").is_none());
	}

	// A new placement advances the fence; the unsent operation retries rather
	// than ending uncertain as POD_INTERRUPTED.
	*runtime.fence.lock().unwrap() = Some(ExecutionFence {
		pod_id: Uuid::from_u128(1),
		pod_generation: NonZeroU64::new(2).unwrap(),
		task_id: Uuid::from_u128(2),
		task_generation: NonZeroU64::new(1).unwrap(),
	});
	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let active = repository.operation.lock().unwrap();
	assert_eq!(active.state.as_str(), "running");
	assert!(active.result.get("placement_stale_since").is_none());
	assert_eq!(runtime.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn submit_stale_generation_times_out_unsent_after_placement_wait() {
	let mut op = operation(SHELL, "prepared");
	op.result = json!({"placement_stale_since": 1.0});
	let (repository, runtime) = repository(op);
	runtime.reply(Err(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::StaleGeneration,
		message: "Task Pod lease has expired".into(),
		call: None,
	}));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let ended = repository.operation.lock().unwrap();
	assert_eq!(ended.state.as_str(), "failed");
	assert_eq!(ended.result["error"]["code"], "TASK_POD_PLACEMENT_CHANGED");
	assert_eq!(ended.result["effects_may_have_occurred"], false);
	assert_eq!(ended.result["termination_confirmed"], true);
}

#[tokio::test]
async fn resent_submit_stale_generation_may_have_run_and_never_moves_placement() {
	use aidash_domain::scratch::execution_pod::ExecutionFence;
	use std::num::NonZeroU64;

	let fence = |generation| ExecutionFence {
		pod_id: Uuid::from_u128(1),
		pod_generation: NonZeroU64::new(generation).unwrap(),
		task_id: Uuid::from_u128(2),
		task_generation: NonZeroU64::new(1).unwrap(),
	};
	// An earlier send recorded its intent; its reply was lost, so the Runner
	// may hold the command on generation 1.
	let mut resent = operation(SHELL, "submitted");
	resent.result = json!({
		"dispatch_pending": true,
		"runner_acknowledged": true,
		"execution_fence": fence(1),
	});
	let (repository, runtime) = repository(resent);
	*runtime.fence.lock().unwrap() = Some(fence(1));
	runtime.reply(Err(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::StaleGeneration,
		message: "Task Pod has ended".into(),
		call: None,
	}));
	let Err(Error::Port(source)) = drive(&repository, Uuid::from_u128(7)).await else {
		panic!("expected PodOutage");
	};
	assert!(source.downcast_ref::<PodOutage>().unwrap().may_have_run);
	{
		let saved = repository.operation.lock().unwrap();
		assert_eq!(saved.state.as_str(), "submitted");
		assert!(saved.result.get("dispatch_pending").is_none());
		assert!(saved.result.get("placement_stale_since").is_none());
		assert_eq!(saved.result["execution_fence"], json!(fence(1)));
	}

	// The generation moved: the command is never sent to the new Pod.
	*runtime.fence.lock().unwrap() = Some(fence(2));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let ended = repository.operation.lock().unwrap();
	assert_eq!(ended.state.as_str(), "uncertain");
	assert_eq!(ended.result["error"]["code"], "POD_INTERRUPTED");
	assert_eq!(runtime.requests.lock().unwrap().len(), 1);
}

#[rstest::rstest]
#[case::session_interrupted(PYTHON, ExecutionPodErrorCode::SessionInterrupted)]
#[case::termination_unconfirmed(SHELL, ExecutionPodErrorCode::TerminationUnconfirmed)]
#[case::purge_in_progress(SHELL, ExecutionPodErrorCode::PurgeInProgress)]
#[tokio::test]
async fn pre_dispatch_submit_refusals_keep_dispatch_pending_and_report_unsent(
	#[case] kind: &str,
	#[case] code: ExecutionPodErrorCode,
) {
	let (repository, runtime) = repository(operation(kind, "prepared"));
	runtime.reply(Err(ExecutionPodError::Remote {
		code: code.clone(),
		message: "pre-dispatch refusal".into(),
		call: None,
	}));
	let Err(Error::Port(source)) = drive(&repository, Uuid::from_u128(7)).await else {
		panic!("expected PodOutage");
	};
	let outage = source.downcast_ref::<PodOutage>().unwrap();
	assert_eq!(outage.code, code);
	assert!(!outage.may_have_run);
	{
		let saved = repository.operation.lock().unwrap();
		assert_eq!(saved.state.as_str(), "submitted");
		assert_eq!(saved.result["dispatch_pending"], true);
	}

	runtime.reply(Ok(reply("running")));
	drive(&repository, Uuid::from_u128(7)).await.unwrap();
	let active = repository.operation.lock().unwrap();
	assert_eq!(active.state.as_str(), "running");
	assert!(active.result.get("dispatch_pending").is_none());
	let requests = runtime.requests.lock().unwrap();
	assert_eq!(requests.len(), 2);
	assert_eq!(requests[0], requests[1]);
}

#[tokio::test]
async fn stalled_readmission_fences_a_delayed_send_before_reporting_failure() {
	for refused in [Some(true), Some(false), None] {
		let mut pending = operation(SHELL, "submitted");
		pending.result = json!({"dispatch_pending":true,"pod_admission_pending":true,"runner_acknowledged":true});
		let (repository, runtime) = repository(pending);
		*runtime.ensure_error.lock().unwrap() = Some(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::SpaceBaseStagingStalled,
			message: "no progress".into(),
			call: None,
		});
		*runtime.refusal.lock().unwrap() = refused.map(|refused| CommandRefusal {
			refused,
			status: None,
		});
		if refused == Some(false) {
			runtime.reply(Ok(reply("running")));
		}
		drive(&repository, Uuid::from_u128(7)).await.unwrap();
		assert!(runtime.requests.lock().unwrap().is_empty());
		let saved = repository.operation.lock().unwrap();
		assert!(saved.result.get("pod_admission_pending").is_none());
		assert!(saved.result.get("dispatch_pending").is_none());
		match refused {
			Some(true) => {
				assert_eq!(saved.state, OperationState::Failed);
				assert_eq!(saved.result["error"]["code"], "SPACE_BASE_STAGING_STALLED");
				assert_eq!(saved.result["effects_may_have_occurred"], false);
			}
			Some(false) => assert_eq!(saved.state, OperationState::Running),
			None => {
				assert_eq!(saved.state, OperationState::Uncertain);
				assert_eq!(saved.result["effects_may_have_occurred"], true);
			}
		}
	}
}
