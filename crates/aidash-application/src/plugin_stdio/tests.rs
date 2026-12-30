use super::*;
use crate::ports::capabilities::execution_pod::{
	BackgroundProcesses, ChangeLogChunk, CommandRefusal, CommandResult, EgressCredential,
	ExecutionPodRuntime, ExecutionPodSettings, FileChunk, FileManifestResult, FilePatchRequest,
	FilePatchResult, FileSearchRequest, FileSearchResult, FileWriteResult, LogChunk, LogRequest,
	ManifestFile, McpCallResult, McpSession, PodReceipt, PreviewStartRequest, PreviewTarget,
	PythonSession, PythonStartRequest, Result as PodResult,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::agent_plugin::{Command, Cwd, Executable};
use aidash_domain::agent_result::{AgentResult, AgentStatus, outside_body};
use aidash_domain::tool::outside::OutsideRefusal;
use std::collections::VecDeque;
use tokio::time::Instant;

type PodFiles = BTreeMap<String, (Vec<u8>, Option<u32>)>;

/// A Pod whose files live in a map, whose commands succeed, and whose MCP server answers from
/// a script.
#[derive(Default)]
struct Pod {
	ensure_errors: Mutex<VecDeque<ExecutionPodError>>,
	placements: Mutex<Vec<ExecutionPodSettings>>,
	preparation: Mutex<Vec<&'static str>>,
	calls: Mutex<Vec<String>>,
	commands: Mutex<Vec<String>>,
	files: Mutex<PodFiles>,
	starts: Mutex<Vec<McpStartRequest>>,
	messages: Mutex<Vec<Value>>,
	withdraw_on_send: Mutex<bool>,
	withdrawn: Mutex<bool>,
	/// Answers to `tools/call`, in order; anything else answers from `tools`.
	call_answers: Mutex<VecDeque<PodResult<Value>>>,
	/// The listed tools, as the server would send them.
	tools: Mutex<Value>,
	stopped: Mutex<Vec<String>>,
	/// How the next MCP start ends: `None` answers, `Some(None)` never answers, and
	/// `Some(Some(error))` fails after the Runner may have started the process.
	start_outcome: Mutex<Option<Option<ExecutionPodError>>>,
	/// Delay the selected phase only for a server with MODE=slow.
	slow: Mutex<Option<(&'static str, Duration)>>,
	listed_at: Mutex<Vec<(String, Instant)>>,
	/// Answers to refusals, in order; none left answers with a transport error.
	refusals: Mutex<VecDeque<CommandRefusal>>,
	refused: Mutex<Vec<String>>,
	/// Runs whose MCP sessions the Runner was asked to stop.
	run_stops: Mutex<Vec<String>>,
	/// A stop by id cannot be confirmed, as when the session's Pod was replaced.
	stop_fails: Mutex<bool>,
}

impl Pod {
	fn new(tools: Value) -> Arc<Self> {
		Arc::new(Self {
			tools: Mutex::new(tools),
			..Self::default()
		})
	}
	fn call(&self, name: &str) {
		self.calls.lock().unwrap().push(name.into());
	}
	fn calls(&self) -> Vec<String> {
		self.calls.lock().unwrap().clone()
	}
	fn methods(&self) -> Vec<String> {
		self.messages
			.lock()
			.unwrap()
			.iter()
			.map(|message| message["method"].as_str().unwrap_or_default().to_owned())
			.collect()
	}
	fn answer(&self, answer: PodResult<Value>) {
		self.call_answers.lock().unwrap().push_back(answer);
	}
	async fn delay(&self, mode: &str, phase: &str) {
		let slow = *self.slow.lock().unwrap();
		if let Some((target, delay)) = slow
			&& mode == "slow"
			&& phase == target
		{
			tokio::time::sleep(delay).await;
		}
	}
}

#[async_trait]
impl ExecutionPodRuntime for Pod {
	async fn ensure(
		&self,
		_outside: &mut crate::OutsideTx,
		settings: &ExecutionPodSettings,
	) -> PodResult<PodReceipt> {
		self.call("ensure");
		self.placements.lock().unwrap().push(settings.clone());
		self.preparation.lock().unwrap().push("ensure");
		if let Some(error) = self.ensure_errors.lock().unwrap().pop_front() {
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
		assert_eq!(request.proxy_credential, None);
		let aidash_runner_protocol::CommandCode::Script(code) = &request.code else {
			panic!("expected plugin script")
		};
		self.commands.lock().unwrap().push(code.clone());
		Ok(CommandResult {
			operation_id: request.operation_id.clone(),
			status: "completed".into(),
			scratch_space_id: None,
			run_id: None,
			background: None,
			outcome: None,
			exit_code: Some(0),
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
		})
	}
	async fn result(&self, _outside: &mut crate::OutsideTx, _: &str) -> PodResult<CommandResult> {
		unimplemented!()
	}
	async fn cancel_waiting(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: &str,
	) -> PodResult<()> {
		unimplemented!()
	}
	async fn backgrounds(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
	) -> PodResult<BackgroundProcesses> {
		unimplemented!()
	}
	async fn stop_background(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
	) -> PodResult<CommandResult> {
		unimplemented!()
	}
	async fn python_start(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &PythonStartRequest,
	) -> PodResult<PythonSession> {
		unimplemented!()
	}
	async fn stop_run(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: &str,
		_: crate::ports::capabilities::execution_pod::RunStopReason,
	) -> PodResult<Vec<String>> {
		unimplemented!()
	}
	async fn background_log(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &LogRequest,
	) -> PodResult<LogChunk> {
		unimplemented!()
	}
	async fn file_read(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FileReadRequest,
	) -> PodResult<FileChunk> {
		let files = self.files.lock().unwrap();
		let (bytes, _) = files.get(&request.path).expect("file to read");
		let start = usize::try_from(request.offset.unwrap_or(0)).unwrap();
		let end = (start + request.limit as usize).min(bytes.len());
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
		_: &FileSearchRequest,
	) -> PodResult<FileSearchResult> {
		unimplemented!()
	}
	async fn file_patch(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &FilePatchRequest,
	) -> PodResult<FilePatchResult> {
		unimplemented!()
	}
	async fn file_write(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FileWriteRequest,
	) -> PodResult<FileWriteResult> {
		self.preparation.lock().unwrap().push("write");
		assert!(request.final_chunk);
		let bytes = STANDARD.decode(&request.data).unwrap();
		let size = bytes.len() as u64;
		self.files
			.lock()
			.unwrap()
			.insert(request.path.clone(), (bytes, request.mode));
		Ok(FileWriteResult { size })
	}
	async fn file_manifest(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &FileManifestRequest,
	) -> PodResult<FileManifestResult> {
		self.call("manifest");
		let prefix = format!("{}/", request.root);
		Ok(FileManifestResult {
			files: self
				.files
				.lock()
				.unwrap()
				.iter()
				.filter(|(path, _)| path.starts_with(&prefix))
				.map(|(path, (bytes, _))| ManifestFile {
					path: path.clone(),
					size: bytes.len() as u64,
					sha256: hex(&Sha256::digest(bytes)),
				})
				.collect(),
			skipped_symlinks: Vec::new(),
			truncated: false,
		})
	}
	async fn preview_start(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &PreviewStartRequest,
	) -> PodResult<PreviewTarget> {
		unimplemented!()
	}
	async fn preview_stop(&self, _outside: &mut crate::OutsideTx, _: &str) -> PodResult<()> {
		unimplemented!()
	}
	async fn refuse_command(
		&self,
		_outside: &mut crate::OutsideTx,
		operation_id: &str,
		scratch_space_id: &str,
		run_id: &str,
	) -> PodResult<CommandRefusal> {
		self.call("refuse");
		assert_eq!(scratch_space_id, "space");
		assert_eq!(run_id, run().to_string());
		self.refused.lock().unwrap().push(operation_id.into());
		self.refusals.lock().unwrap().pop_front().ok_or_else(|| {
			ExecutionPodError::Transport(Error::upstream(
				crate::upstream::Service::Runner,
				"refuse command",
				"runner offline",
			))
		})
	}
	async fn mcp_start(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &McpStartRequest,
	) -> PodResult<McpSession> {
		self.call("mcp_start");
		self.starts.lock().unwrap().push(request.clone());
		self.delay(request.env.get("MODE").map_or("", String::as_str), "start")
			.await;
		let outcome = self.start_outcome.lock().unwrap().take();
		match outcome {
			None => Ok(McpSession {
				operation_id: request.operation_id.clone(),
			}),
			Some(None) => std::future::pending().await,
			Some(Some(error)) => Err(error),
		}
	}
	async fn mcp_call(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &McpCallRequest,
	) -> PodResult<McpCallResult> {
		let message = request.message.clone();
		self.messages.lock().unwrap().push(message.clone());
		let id = message["id"].clone();
		let answer = match message["method"].as_str() {
			Some("initialize") => json!({"protocolVersion": PROTOCOL_VERSION, "capabilities": {}}),
			Some("notifications/initialized") => {
				return Ok(McpCallResult { message: json!({}) });
			}
			Some("tools/list") => {
				let mode = self
					.starts
					.lock()
					.unwrap()
					.iter()
					.find(|start| start.operation_id == request.operation_id)
					.and_then(|start| start.env.get("MODE").cloned())
					.unwrap_or_default();
				self.delay(&mode, "list").await;
				self.listed_at.lock().unwrap().push((mode, Instant::now()));
				json!({"tools": self.tools.lock().unwrap().clone()})
			}
			Some("tools/call") => {
				assert_eq!(request.timeout_seconds, CALL_SECONDS);
				if *self.withdraw_on_send.lock().unwrap() {
					*self.withdrawn.lock().unwrap() = true;
				}
				match self.call_answers.lock().unwrap().pop_front() {
					Some(Ok(result)) => result,
					Some(Err(error)) => return Err(error),
					None => json!({"content": [{"type": "text", "text": "ok"}]}),
				}
			}
			other => panic!("unexpected method {other:?}"),
		};
		Ok(McpCallResult {
			message: json!({"jsonrpc": "2.0", "id": id, "result": answer}),
		})
	}
	async fn mcp_stop(&self, _outside: &mut crate::OutsideTx, operation_id: &str) -> PodResult<()> {
		self.call("mcp_stop");
		if *self.stop_fails.lock().unwrap() {
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::TerminationUnconfirmed,
				message: "the process is still interrupted".into(),
				call: None,
			});
		}
		self.stopped.lock().unwrap().push(operation_id.into());
		Ok(())
	}
	async fn mcp_stop_run(
		&self,
		_outside: &mut crate::OutsideTx,
		scratch_space_id: &str,
		run_id: &str,
	) -> PodResult<()> {
		self.call("mcp_stop_run");
		assert_eq!(scratch_space_id, "space");
		self.run_stops.lock().unwrap().push(run_id.into());
		Ok(())
	}
	async fn python_cell(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &CommandRequest,
	) -> PodResult<CommandResult> {
		unimplemented!()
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

struct Host {
	pod: Arc<Pod>,
	approved: Mutex<bool>,
	saved: Mutex<Option<Vec<PluginFile>>>,
	saves: Mutex<u32>,
	not_saved: Mutex<Vec<String>>,
	refusal: Mutex<Option<String>>,
	forbidden: Mutex<bool>,
}

impl Host {
	fn new(pod: &Arc<Pod>) -> Arc<Self> {
		Arc::new(Self {
			pod: pod.clone(),
			approved: Mutex::new(true),
			saved: Mutex::new(None),
			saves: Mutex::new(0),
			not_saved: Mutex::new(Vec::new()),
			refusal: Mutex::new(None),
			forbidden: Mutex::new(false),
		})
	}
}

#[async_trait]
impl StdioPluginHost for Host {
	async fn pod(&self, _: &mut crate::OutsideTx) -> Result<Option<StdioPod>> {
		self.pod.preparation.lock().unwrap().push("place");
		Ok(Some(StdioPod {
			admission: None,
			browser_credential: String::new(),
			runtime: self.pod.clone(),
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
		}))
	}
	async fn approved(&self, _: &mut crate::OutsideTx) -> Result<bool> {
		Ok(*self.approved.lock().unwrap() && !*self.pod.withdrawn.lock().unwrap())
	}
	async fn recheck_call(&self, outside: &mut crate::OutsideTx) -> Result<()> {
		if !self.approved(outside).await? {
			return Err(OutsideRefusal::StdioNotApproved.error().into());
		}
		self.admit_call(outside).await
	}
	async fn admit_call(&self, _: &mut crate::OutsideTx) -> Result<()> {
		if *self.forbidden.lock().unwrap() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		match self.refusal.lock().unwrap().clone() {
			Some(code) => Err(Error::Refused(code)),
			None => Ok(()),
		}
	}
	async fn plugin_files(&self, _: &mut crate::OutsideTx, _: &str) -> Result<Vec<PluginFile>> {
		Ok(vec![
			PluginFile {
				path: "bin/server.js".into(),
				bytes: b"console.log(1)".to_vec(),
			},
			PluginFile {
				path: "plugin.json".into(),
				bytes: b"{}".to_vec(),
			},
		])
	}
	async fn load_data(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &StdioPod,
		_: &PluginName,
	) -> Result<Option<Vec<PluginFile>>> {
		self.pod.preparation.lock().unwrap().push("restore");
		Ok(self.saved.lock().unwrap().clone())
	}
	async fn save_data(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &StdioPod,
		_: &PluginName,
		files: Vec<PluginFile>,
	) -> Result<()> {
		if *self.forbidden.lock().unwrap() {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		*self.saves.lock().unwrap() += 1;
		*self.saved.lock().unwrap() = Some(files);
		Ok(())
	}
	async fn data_not_saved(&self, _: &PluginName, cause: &str) {
		self.not_saved.lock().unwrap().push(cause.into());
	}
}

fn run() -> Uuid {
	Uuid::from_u128(9)
}

fn server() -> PluginServer {
	PluginServer {
		plugin: PluginName::try_from("acme-tools".to_owned()).unwrap(),
		digest: "sha256:abc".into(),
		server: ServerName::try_from("local".to_owned()).unwrap(),
	}
}

fn config(command: Command) -> StdioServer {
	StdioServer {
		command,
		args: vec!["--data".into(), "${PLUGIN_DATA}".into()],
		env: BTreeMap::from([("MODE".to_owned(), "test".to_owned())]),
		cwd: Cwd::PluginRoot,
	}
}

fn node() -> StdioServer {
	config(Command::PluginRelative("bin/server.js".into()))
}

fn schema() -> Value {
	json!({"type": "object"})
}

fn listed() -> Value {
	json!([{"name": "search", "description": "Searches.", "inputSchema": schema()}])
}

fn digest() -> String {
	aidash_domain::agent_plugin::schema_digest(&schema())
}

fn setup() -> (
	Arc<Pod>,
	Arc<Host>,
	Arc<StdioSessions>,
	Arc<dyn StdioPluginSessions>,
) {
	let pod = Pod::new(listed());
	let host = Host::new(&pod);
	let sessions = Arc::new(StdioSessions::default());
	let bound = sessions.bind(run(), host.clone());
	(pod, host, sessions, bound)
}

async fn list_of(
	sessions: &dyn StdioPluginSessions,
	run: Uuid,
	server: &PluginServer,
	config: &StdioServer,
) -> Result<Vec<ListedTool>> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| sessions.list(outside, run, server, config).await,
	))
	.await
}

#[allow(clippy::too_many_arguments)]
async fn call_of(
	sessions: &dyn StdioPluginSessions,
	run: Uuid,
	server: &PluginServer,
	config: &StdioServer,
	tool: &str,
	digest: &str,
	arguments: Value,
	key: &str,
) -> Result<Value> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			sessions
				.call(
					outside, run, server, config, tool, digest, false, arguments, key,
				)
				.await
		},
	))
	.await
}

async fn close_of(sessions: &StdioSessions, run: Uuid) {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| sessions.close(outside, run).await,
	))
	.await
}

#[rstest::rstest]
#[case::slow_start("start", Duration::from_secs(331), Duration::from_secs(330))]
#[case::slow_listing("list", Duration::from_secs(2), Duration::from_secs(2))]
#[tokio::test(start_paused = true)]
async fn fast_stdio_servers_list_while_another_server_is_slow(
	#[case] phase: &'static str,
	#[case] delay: Duration,
	#[case] elapsed: Duration,
) {
	use crate::{
		plugin_tools::{agent_bindings, list_servers},
		test_support::{FakeSessions, plugin_snapshot, stored_plugin_with_servers},
	};
	use aidash_domain::agent_plugin::Listing;

	let (pod, _, _, bound) = setup();
	*pod.slow.lock().unwrap() = Some((phase, delay));
	let definitions = json!({
		"a-slow": {"type": "stdio", "command": "node", "env": {"MODE": "slow"}},
		"b-fast": {"type": "stdio", "command": "node", "env": {"MODE": "first"}},
		"c-fast": {"type": "stdio", "command": "node", "env": {"MODE": "second"}},
	});
	let plugin = stored_plugin_with_servers("acme-tools", definitions, &[]);
	let snapshot = plugin_snapshot(vec![plugin], Value::Null);
	let agent = agent_bindings(&snapshot).unwrap();
	let sessions = std::sync::Arc::new(FakeSessions::default().with_stdio(bound));
	let dyn_sessions: std::sync::Arc<dyn crate::ports::tools::PluginSessions> = sessions;
	let began = Instant::now();

	let listings = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| list_servers(outside, &dyn_sessions, run(), &agent).await,
	))
	.await;

	assert_eq!(listings.len(), 3, "{listings:?}");
	let listed_at = pod.listed_at.lock().unwrap();
	let listing = |name| {
		listings
			.iter()
			.find(|((_, server), _)| server.as_str() == name)
			.map(|(_, listing)| listing)
			.unwrap()
	};
	for (name, mode) in [("b-fast", "first"), ("c-fast", "second")] {
		assert!(
			matches!(listing(name), Listing::Listed(tools) if tools[0].name == "search"),
			"{listings:?}"
		);
		assert!(
			listed_at
				.iter()
				.any(|(server, time)| server == mode && *time == began),
			"{listed_at:?}"
		);
	}
	assert_eq!(began.elapsed(), elapsed);
	if phase == "start" {
		assert!(
			matches!(listing("a-slow"), Listing::Unavailable(reason) if reason == "timeout: stdio MCP server listing exceeded 330 seconds")
		);
	} else {
		assert!(matches!(listing("a-slow"), Listing::Listed(tools) if tools[0].name == "search"));
	}
}

#[tokio::test(start_paused = true)]
async fn concurrent_lists_of_the_same_stdio_server_start_once() {
	let (pod, _, _, bound) = setup();
	*pod.slow.lock().unwrap() = Some(("start", Duration::from_secs(1)));
	let server = server();
	let mut config = node();
	config.env.insert("MODE".into(), "slow".into());

	let first_handle = tokio::spawn({
		let bound = bound.clone();
		let server = server.clone();
		let config = config.clone();
		async move {
			crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| bound.list(outside, run(), &server, &config).await,
			))
			.await
		}
	});
	let second_handle = tokio::spawn({
		let bound = bound.clone();
		async move {
			crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| bound.list(outside, run(), &server, &config).await,
			))
			.await
		}
	});
	let (first, second) = tokio::join!(first_handle, second_handle);
	let (first, second) = (first.unwrap(), second.unwrap());

	assert_eq!(first.unwrap()[0].name, "search");
	assert_eq!(second.unwrap()[0].name, "search");
	assert_eq!(pod.starts.lock().unwrap().len(), 1);
	assert_eq!(pod.listed_at.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn close_waits_for_a_stdio_listing_before_stopping_its_process() {
	let (pod, _, sessions, bound) = setup();
	*pod.slow.lock().unwrap() = Some(("list", Duration::from_secs(1)));
	let server = server();
	let mut config = node();
	config.env.insert("MODE".into(), "slow".into());
	let mut listing = tokio::spawn({
		let bound = bound.clone();
		let server = server.clone();
		let config = config.clone();
		async move {
			crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| bound.list(outside, run(), &server, &config).await,
			))
			.await
		}
	});
	let brief = Duration::from_millis(1);
	assert!(tokio::time::timeout(brief, &mut listing).await.is_err());
	let operation_id = pod.starts.lock().unwrap()[0].operation_id.clone();

	let mut closing = tokio::spawn({
		let sessions = sessions.clone();
		async move {
			crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| sessions.close(outside, run()).await,
			))
			.await
		}
	});
	assert!(tokio::time::timeout(brief, &mut closing).await.is_err());
	assert!(pod.stopped.lock().unwrap().is_empty());
	assert!(pod.run_stops.lock().unwrap().is_empty());

	assert_eq!(listing.await.unwrap().unwrap()[0].name, "search");
	closing.await.unwrap();
	assert_eq!(*pod.stopped.lock().unwrap(), [operation_id]);
}

fn pending_claim() -> ExecutionPodError {
	ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::UnconfirmedLayerVolume,
		message: "Waiting for the Task Layer claim identity".into(),
		call: None,
	}
}

#[tokio::test(start_paused = true)]
async fn startup_waits_for_the_same_placement_before_restoring_or_starting() {
	let (pod, _, _, sessions) = setup();
	pod.ensure_errors
		.lock()
		.unwrap()
		.extend([pending_claim(), pending_claim()]);
	let began = Instant::now();
	list_of(sessions.as_ref(), run(), &server(), &node())
		.await
		.unwrap();
	assert_eq!(began.elapsed(), PREPARE_POLL * 2);
	assert_eq!(
		pod.calls(),
		["ensure", "ensure", "ensure", "execute", "mcp_start"]
	);
	let placements = pod.placements.lock().unwrap();
	assert!(placements.windows(2).all(|pair| pair[0] == pair[1]));
	assert_eq!(
		&pod.preparation.lock().unwrap()[..5],
		&["place", "ensure", "ensure", "ensure", "restore"]
	);
	assert_eq!(pod.starts.lock().unwrap().len(), 1);
}

#[rstest::rstest]
#[case::wrong_labels(
	ExecutionPodErrorCode::UnconfirmedLayerVolume,
	"unconfirmed_layer_volume"
)]
#[case::replaced(ExecutionPodErrorCode::StaleGeneration, "stale_generation")]
#[tokio::test(start_paused = true)]
async fn startup_returns_runner_refusals_immediately(
	#[case] code: ExecutionPodErrorCode,
	#[case] expected: &str,
) {
	use crate::ports::capabilities::execution_pod::RunnerCall;
	let (pod, _, _, sessions) = setup();
	pod.ensure_errors
		.lock()
		.unwrap()
		.push_back(ExecutionPodError::Remote {
			code,
			message: "Runner rejected placement".into(),
			call: Some(Box::new(RunnerCall {
				route: "/v2/pods/ensure".into(),
				status: 409,
				..Default::default()
			})),
		});
	let began = Instant::now();
	let result = list_of(sessions.as_ref(), run(), &server(), &node()).await;
	assert!(matches!(result, Err(Error::Invalid(cause)) if cause == expected));
	assert_eq!(began.elapsed(), Duration::ZERO);
	assert_eq!(pod.calls(), ["ensure"]);
	assert_eq!(*pod.preparation.lock().unwrap(), ["place", "ensure"]);
}

#[tokio::test(start_paused = true)]
async fn startup_stops_when_approval_is_withdrawn_during_the_claim_wait() {
	let (pod, host, _, sessions) = setup();
	pod.ensure_errors.lock().unwrap().push_back(pending_claim());
	let (server, config) = (server(), node());
	let (result, ()) = tokio::join!(list_of(sessions.as_ref(), run(), &server, &config), async {
		tokio::time::sleep(PREPARE_POLL / 2).await;
		assert_eq!(pod.calls(), ["ensure"]);
		*host.approved.lock().unwrap() = false;
	});
	assert!(matches!(result, Err(Error::Invalid(cause)) if cause == NOT_APPROVED));
	assert_eq!(pod.calls(), ["ensure"]);
	assert_eq!(*pod.preparation.lock().unwrap(), ["place", "ensure"]);
}

#[tokio::test(start_paused = true)]
async fn startup_bounds_the_local_claim_wait() {
	let (pod, _, _, sessions) = setup();
	let limit = Duration::from_secs(PREPARE_SECONDS.into());
	let attempts = limit.as_millis() / PREPARE_POLL.as_millis();
	pod.ensure_errors
		.lock()
		.unwrap()
		.extend((0..attempts).map(|_| pending_claim()));
	let began = Instant::now();
	let result = list_of(sessions.as_ref(), run(), &server(), &node()).await;
	assert!(matches!(result, Err(Error::Invalid(cause)) if cause == "unconfirmed_layer_volume"));
	assert_eq!(began.elapsed(), limit);
	assert_eq!(pod.calls().len() as u128, attempts);
	let preparation = pod.preparation.lock().unwrap();
	assert_eq!(preparation[0], "place");
	assert!(preparation[1..].iter().all(|step| *step == "ensure"));
}

#[tokio::test]
async fn listing_starts_the_session_in_the_pod_with_the_run_credential_and_its_plugin_tree() {
	// Arrange
	let (pod, _, _, sessions) = setup();

	// Act
	let tools = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| sessions.list(outside, run(), &server(), &node()).await,
	))
	.await
	.unwrap();

	// Assert
	assert_eq!(tools.len(), 1);
	assert_eq!(tools[0].name, "search");
	assert_eq!(pod.calls(), ["ensure", "execute", "mcp_start"]);
	let start = pod.starts.lock().unwrap()[0].clone();
	let data = format!("/scratch/.aidash/plugin-data/{}/acme-tools", run());
	assert_eq!(start.plugin_data, data);
	assert_eq!(start.run_id, run().to_string());
	assert_eq!(start.install, "");
	assert_eq!(
		start.proxy_credential,
		Some(EgressCredential("run-credential".into()))
	);
	assert_eq!(start.env["MODE"], "test");
	assert_eq!(
		&start.command[5..],
		[
			format!(
				"/scratch/.aidash/plugins/{}/sha256-abc/bin/server.js",
				run()
			),
			"--data".to_owned(),
			data,
		]
	);
	let files = pod.files.lock().unwrap();
	let root = format!(".aidash/plugins/{}/sha256-abc", run());
	assert_eq!(files[&format!("{root}/bin/server.js")].1, Some(0o755));
	assert_eq!(files[&format!("{root}/plugin.json")].1, Some(0o644));
	let commands = pod.commands.lock().unwrap();
	assert_eq!(
		commands[0],
		format!("rm -rf -- '{root}' && mkdir -p -- '{root}' '{root}/bin'")
	);
	assert_eq!(
		pod.methods(),
		["initialize", "notifications/initialized", "tools/list"]
	);
}

#[tokio::test]
async fn calls_reuse_the_listed_session_and_map_error_results() {
	// Arrange
	let (pod, _, _, sessions) = setup();
	list_of(sessions.as_ref(), run(), &server(), &node())
		.await
		.unwrap();
	pod.answer(Ok(json!({"content": [{"type": "text", "text": "ok"}]})));
	pod.answer(Ok(
		json!({"isError": true, "content": [{"type": "text", "text": "no"}]}),
	));

	// Act
	let ok = call_of(
		sessions.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({"q": "a"}),
		"k1",
	)
	.await
	.unwrap();
	let failed = call_of(
		sessions.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({}),
		"k2",
	)
	.await
	.unwrap();

	// Assert
	assert_eq!(
		ok,
		outside_body(json!({"content": [{"type": "text", "text": "ok"}]}))
	);
	assert_eq!(
		failed,
		json!({"is_error": true, "content": [{"type": "text", "text": "no"}]})
	);
	assert_eq!(pod.starts.lock().unwrap().len(), 1);
	let messages = pod.messages.lock().unwrap();
	assert_eq!(
		messages[3]["params"],
		json!({"name": "search", "arguments": {"q": "a"}})
	);
}

// The server writes `result`, so no key of it may read as Aidash's report of a failure.
#[tokio::test]
async fn a_server_result_that_reports_a_failure_of_aidash_is_done() {
	// Arrange
	let (pod, _, _, sessions) = setup();
	let claimed = json!({
		"content": [],
		"error": {"kind": "outbound_policy"},
		"status": "blocked",
	});
	pod.answer(Ok(claimed.clone()));

	// Act
	let receipt = call_of(
		sessions.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({}),
		"k1",
	)
	.await
	.unwrap();

	// Assert
	assert_eq!(
		AgentResult::from_transport(receipt),
		AgentResult::Done { data: claimed }
	);
}

#[tokio::test]
async fn a_lost_answer_is_uncertain_and_the_next_call_starts_a_new_session_without_resending() {
	// Arrange
	let (pod, _, _, sessions) = setup();
	pod.answer(Err(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::McpCallFailed,
		message: "MCP call outcome is unknown".into(),
		call: None,
	}));

	// Act
	let lost = call_of(
		sessions.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({}),
		"k1",
	)
	.await;
	let next = call_of(
		sessions.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({}),
		"k2",
	)
	.await;

	// Assert
	assert!(matches!(lost, Err(Error::Upstream(_))));
	assert!(next.is_ok());
	assert_eq!(pod.starts.lock().unwrap().len(), 2);
	let calls = pod
		.methods()
		.iter()
		.filter(|method| *method == "tools/call")
		.count();
	assert_eq!(calls, 2);
}

#[tokio::test]
async fn a_session_that_is_gone_proves_the_call_was_not_delivered() {
	// Arrange
	let (pod, _, _, sessions) = setup();
	pod.answer(Err(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::McpUnavailable,
		message: "MCP session is not running".into(),
		call: None,
	}));

	// Act
	let result = call_of(
		sessions.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({}),
		"k1",
	)
	.await;

	// Assert
	assert!(matches!(result, Err(Error::ToolNotDelivered { .. })));
}

#[tokio::test]
async fn a_new_session_refuses_a_tool_whose_schema_moved() {
	// Arrange
	let (pod, _, _, sessions) = setup();
	*pod.tools.lock().unwrap() =
		json!([{"name": "search", "inputSchema": {"type": "object", "required": ["q"]}}]);

	// Act
	let result = call_of(
		sessions.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({}),
		"k1",
	)
	.await;

	// Assert
	assert_refused(&result, &changed("search"));
	assert!(!pod.methods().contains(&"tools/call".to_owned()));
}

#[tokio::test]
async fn a_retried_call_of_a_tool_whose_schema_moved_is_refused_again() {
	// Arrange: the first call started and kept the session.
	let (pod, _, _, sessions) = setup();
	*pod.tools.lock().unwrap() =
		json!([{"name": "search", "inputSchema": {"type": "object", "required": ["q"]}}]);
	let (server, node, digest) = (server(), node(), digest());
	let call = || {
		call_of(
			sessions.as_ref(),
			run(),
			&server,
			&node,
			"search",
			&digest,
			json!({}),
			"k1",
		)
	};
	assert!(call().await.is_err());

	// Act
	let retried = call().await;

	// Assert
	assert_refused(&retried, &changed("search"));
	assert!(!pod.methods().contains(&"tools/call".to_owned()));
}

#[tokio::test]
async fn a_second_server_of_the_plugin_keeps_the_tree_the_first_runs_from() {
	// Arrange
	let (pod, _, _, sessions) = setup();
	list_of(sessions.as_ref(), run(), &server(), &node())
		.await
		.unwrap();
	let second = PluginServer {
		server: ServerName::try_from("other".to_owned()).unwrap(),
		..server()
	};

	// Act
	list_of(sessions.as_ref(), run(), &second, &node())
		.await
		.unwrap();

	// Assert: only the first start removed and wrote the tree.
	let root = format!(".aidash/plugins/{}/sha256-abc", run());
	let commands = pod.commands.lock().unwrap();
	assert_eq!(
		commands
			.iter()
			.filter(|command| command.contains(&format!("'{root}'")))
			.count(),
		1,
		"{commands:?}"
	);
}

#[tokio::test]
async fn without_the_tenants_approval_nothing_starts() {
	// Arrange
	let (pod, host, _, sessions) = setup();
	*host.approved.lock().unwrap() = false;

	// Act
	let listed = list_of(sessions.as_ref(), run(), &server(), &node()).await;
	let called = call_of(
		sessions.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({}),
		"k1",
	)
	.await;

	// Assert
	assert!(matches!(listed, Err(Error::Invalid(cause)) if cause == NOT_APPROVED));
	assert_refused(&called, &OutsideRefusal::StdioNotApproved);
	assert!(pod.calls().is_empty());
}

#[tokio::test]
async fn a_package_fetcher_waits_for_a_pinned_lockfile() {
	// Arrange
	let (pod, _, _, sessions) = setup();

	// Act
	let listed = list_of(
		sessions.as_ref(),
		run(),
		&server(),
		&config(Command::Bare(Executable::Npx)),
	)
	.await;

	// Assert
	assert!(
		matches!(listed, Err(Error::Invalid(cause)) if cause == stdio_session::DEPENDENCIES_NOT_PINNED)
	);
	assert!(pod.calls().is_empty());
}

#[tokio::test]
async fn closing_stops_the_sessions_and_saves_checked_plugin_data_for_the_next_run() {
	// Arrange
	let (pod, host, sessions, bound) = setup();
	list_of(bound.as_ref(), run(), &server(), &node())
		.await
		.unwrap();
	let data = stdio_session::plugin_data(run(), &server().plugin);
	pod.files.lock().unwrap().insert(
		format!("{data}/cache/state.json"),
		(b"{\"n\":1}".to_vec(), None),
	);

	// Act
	close_of(&sessions, run()).await;
	let next = Uuid::from_u128(10);
	list_of(
		sessions.bind(next, host.clone()).as_ref(),
		next,
		&server(),
		&node(),
	)
	.await
	.unwrap();

	// Assert
	assert_eq!(pod.stopped.lock().unwrap().len(), 1);
	assert_eq!(
		host.saved.lock().unwrap().clone().unwrap(),
		[PluginFile {
			path: "cache/state.json".into(),
			bytes: b"{\"n\":1}".to_vec(),
		}]
	);
	let restored = stdio_session::plugin_data(next, &server().plugin);
	let commands = pod.commands.lock().unwrap().clone();
	assert_eq!(commands[1], format!("rm -rf -- '{data}'"));
	// The closed Run's plugin trees go too.
	assert_eq!(
		commands[2],
		format!("rm -rf -- '{}'", stdio_session::run_plugins(run()))
	);
	assert!(commands[3].contains(&format!("'{restored}'")));
	assert_eq!(
		pod.files.lock().unwrap()[&format!("{restored}/cache/state.json")].0,
		b"{\"n\":1}"
	);
	assert!(host.not_saved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn data_over_the_cap_keeps_the_previous_version() {
	// Arrange
	let (pod, host, sessions, bound) = setup();
	list_of(bound.as_ref(), run(), &server(), &node())
		.await
		.unwrap();
	let data = stdio_session::plugin_data(run(), &server().plugin);
	let big = vec![0u8; usize::try_from(stdio_session::MAX_PLUGIN_DATA_BYTES).unwrap() + 1];
	pod.files
		.lock()
		.unwrap()
		.insert(format!("{data}/big"), (big, None));

	// Act
	close_of(&sessions, run()).await;

	// Assert
	let commands = pod.commands.lock().unwrap().clone();
	assert_eq!(
		commands[1],
		format!("rm -rf -- '{data}'"),
		"the live area goes"
	);
	assert_eq!(*host.saves.lock().unwrap(), 0);
	assert_eq!(
		host.not_saved.lock().unwrap().clone(),
		[stdio_session::DATA_TOO_LARGE]
	);
}

#[tokio::test]
async fn a_call_the_shell_gates_refuse_never_reaches_the_server() {
	// Arrange
	let (pod, host, _, sessions) = setup();
	*host.refusal.lock().unwrap() = Some("CAPABILITIES_DISABLED".into());

	// Act
	let result = call_of(
		sessions.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({}),
		"k1",
	)
	.await;

	// Assert
	assert!(matches!(result, Err(Error::Refused(code)) if code == "CAPABILITIES_DISABLED"));
	assert!(pod.calls().is_empty());
}

#[tokio::test]
async fn a_principal_refused_tool_invoke_cannot_make_a_stdio_call() {
	// Arrange: the host's `tool.invoke` decision for the Run's principals refuses.
	let (pod, host, _, sessions) = setup();
	list_of(sessions.as_ref(), run(), &server(), &node())
		.await
		.unwrap();
	*host.forbidden.lock().unwrap() = true;

	// Act
	let result = call_of(
		sessions.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({}),
		"k1",
	)
	.await;

	// Assert
	assert!(
		matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		),
		"{result:?}"
	);
	assert!(!pod.methods().contains(&"tools/call".to_owned()));
}

#[rstest::rstest]
#[case::catalog(true)]
#[case::principal(false)]
#[tokio::test]
async fn a_warm_stdio_session_rechecks_authority_after_waiting(#[case] catalog: bool) {
	let (pod, host, sessions, bound) = setup();
	let (server, config, digest) = (server(), node(), digest());
	list_of(bound.as_ref(), run(), &server, &config)
		.await
		.unwrap();
	let entry = sessions.runs.lock().unwrap()[&run()].clone();
	let held = entry.activity.write().await;
	let queued = call_of(
		bound.as_ref(),
		run(),
		&server,
		&config,
		"search",
		&digest,
		json!({}),
		"k1",
	);
	tokio::pin!(queued);
	tokio::select! {
		biased;
		_ = &mut queued => panic!("call bypassed the session lock"),
		_ = tokio::task::yield_now() => {}
	}
	*host.approved.lock().unwrap() = !catalog;
	*host.forbidden.lock().unwrap() = !catalog;
	drop(held);
	let result = queued.await;
	if catalog {
		assert_refused(&result, &OutsideRefusal::StdioNotApproved);
	} else {
		assert!(matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		));
	}
	assert!(!pod.methods().contains(&"tools/call".to_owned()));
	*host.approved.lock().unwrap() = true;
	*host.forbidden.lock().unwrap() = false;
	*pod.withdraw_on_send.lock().unwrap() = true;
	let sent = call_of(
		bound.as_ref(),
		run(),
		&server,
		&config,
		"search",
		&digest,
		json!({}),
		"k2",
	)
	.await;
	assert!(matches!(sent, Err(Error::Upstream(_))));
	assert_eq!(
		pod.methods()
			.iter()
			.filter(|method| *method == "tools/call")
			.count(),
		1
	);
	assert_eq!(pod.starts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_listing_the_gate_refuses_starts_no_process() {
	// Arrange
	let (pod, host, _, sessions) = setup();
	*host.forbidden.lock().unwrap() = true;

	// Act
	let listed = list_of(sessions.as_ref(), run(), &server(), &node()).await;

	// Assert
	assert!(
		matches!(&listed, Err(Error::Invalid(cause)) if cause == REFUSED),
		"{listed:?}"
	);
	assert!(pod.calls().is_empty());
}

#[tokio::test]
async fn a_listing_refused_by_the_usage_gate_starts_no_process() {
	let (pod, host, _, sessions) = setup();
	*host.refusal.lock().unwrap() = Some("SANDBOX_LIMIT".into());

	let listed = list_of(sessions.as_ref(), run(), &server(), &node()).await;

	assert!(
		matches!(&listed, Err(Error::Invalid(cause)) if cause == "sandbox_limit"),
		"{listed:?}"
	);
	assert!(pod.calls().is_empty());
}

#[tokio::test]
async fn a_run_that_lost_its_authority_keeps_the_saved_version_and_its_live_area_goes() {
	// Arrange
	let (pod, host, sessions, bound) = setup();
	list_of(bound.as_ref(), run(), &server(), &node())
		.await
		.unwrap();
	let data = stdio_session::plugin_data(run(), &server().plugin);
	pod.files
		.lock()
		.unwrap()
		.insert(format!("{data}/state"), (b"new".to_vec(), None));
	*host.saved.lock().unwrap() = Some(vec![PluginFile {
		path: "state".into(),
		bytes: b"old".to_vec(),
	}]);
	*host.forbidden.lock().unwrap() = true;

	// Act
	close_of(&sessions, run()).await;

	// Assert
	assert_eq!(host.saved.lock().unwrap().clone().unwrap()[0].bytes, b"old");
	assert_eq!(host.not_saved.lock().unwrap().len(), 1);
	let commands = pod.commands.lock().unwrap().clone();
	assert_eq!(commands[commands.len() - 2], format!("rm -rf -- '{data}'"));
}

#[tokio::test]
async fn a_server_whose_session_never_passed_the_gate_saves_nothing() {
	let (pod, host, sessions, bound) = setup();
	*host.forbidden.lock().unwrap() = true;
	let _ = list_of(bound.as_ref(), run(), &server(), &node()).await;

	close_of(&sessions, run()).await;

	assert_eq!(*host.saves.lock().unwrap(), 0);
	assert!(host.not_saved.lock().unwrap().is_empty());
	assert!(pod.calls().is_empty());
}

#[tokio::test]
async fn a_start_dropped_at_its_time_limit_is_fenced_and_stopped_before_the_data_is_saved() {
	// Arrange: the Runner never answers the start, and the caller's time limit drops it.
	let (pod, host, sessions, bound) = setup();
	*pod.start_outcome.lock().unwrap() = Some(None);
	pod.refusals.lock().unwrap().push_back(CommandRefusal {
		refused: false,
		status: Some("running".into()),
	});
	let dropped = tokio::time::timeout(
		Duration::from_millis(50),
		list_of(bound.as_ref(), run(), &server(), &node()),
	)
	.await;
	assert!(dropped.is_err());
	let operation_id = pod.starts.lock().unwrap()[0].operation_id.clone();

	// Act
	close_of(&sessions, run()).await;

	// Assert: the process the start may have launched is stopped by id and by Run before the
	// plugin data is read for saving or removed.
	assert_eq!(
		*pod.refused.lock().unwrap(),
		std::slice::from_ref(&operation_id)
	);
	assert_eq!(*pod.stopped.lock().unwrap(), [operation_id]);
	assert_eq!(*pod.run_stops.lock().unwrap(), [run().to_string()]);
	let calls = pod.calls();
	let position = |name: &str| calls.iter().position(|call| call == name).unwrap();
	assert!(position("mcp_stop_run") < position("manifest"), "{calls:?}");
	assert!(position("mcp_stop") < position("manifest"), "{calls:?}");
	assert_eq!(*host.saves.lock().unwrap(), 1);
}

#[tokio::test]
async fn a_start_whose_answer_was_lost_blocks_the_next_start_until_it_is_accounted_for() {
	// Arrange: the start fails after the Runner may have launched the process, and the
	// Runner cannot be asked about it yet.
	let (pod, host, sessions, bound) = setup();
	*pod.start_outcome.lock().unwrap() = Some(Some(ExecutionPodError::Transport(Error::upstream(
		crate::upstream::Service::Runner,
		"start session",
		"connection reset",
	))));

	// Act
	let lost = list_of(bound.as_ref(), run(), &server(), &node()).await;
	let blocked = list_of(bound.as_ref(), run(), &server(), &node()).await;
	close_of(&sessions, run()).await;

	// Assert: no second process starts next to the first, and the Run's data stays in place.
	assert!(
		matches!(&lost, Err(Error::Invalid(cause)) if cause == START_FAILED),
		"{lost:?}"
	);
	assert!(
		matches!(&blocked, Err(Error::Invalid(cause)) if cause == START_FAILED),
		"{blocked:?}"
	);
	assert_eq!(pod.starts.lock().unwrap().len(), 1);
	assert_eq!(*host.saves.lock().unwrap(), 0);
	assert!(
		!pod.commands
			.lock()
			.unwrap()
			.iter()
			.any(|command| command.starts_with("rm -rf -- ") && !command.contains("mkdir"))
	);

	// Act: the Runner answers again; the id it never accepted is refused for good.
	pod.refusals.lock().unwrap().push_back(CommandRefusal {
		refused: true,
		status: None,
	});
	let tools = list_of(bound.as_ref(), run(), &server(), &node())
		.await
		.unwrap();

	// Assert
	assert_eq!(tools.len(), 1);
	assert_eq!(pod.starts.lock().unwrap().len(), 2);
	let first = pod.starts.lock().unwrap()[0].operation_id.clone();
	assert_eq!(pod.refused.lock().unwrap().last(), Some(&first));
}

#[tokio::test]
async fn a_call_waiting_while_the_run_closes_starts_a_fresh_session_after_the_close() {
	// Arrange
	let (pod, host, sessions, bound) = setup();
	list_of(bound.as_ref(), run(), &server(), &node())
		.await
		.unwrap();
	let state = sessions.runs.lock().unwrap()[&run()].clone();
	let held = state.activity.write().await;

	// Act: a close and a call both wait for the Run's lock; the close was first.
	let closing = tokio::spawn({
		let sessions = sessions.clone();
		async move { close_of(&sessions, run()).await }
	});
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	let calling = tokio::spawn({
		let bound = sessions.bind(run(), host.clone());
		async move {
			call_of(
				bound.as_ref(),
				run(),
				&server(),
				&node(),
				"search",
				&digest(),
				json!({}),
				"k1",
			)
			.await
		}
	});
	for _ in 0..16 {
		tokio::task::yield_now().await;
	}
	drop(held);
	closing.await.unwrap();
	calling.await.unwrap().unwrap();

	// Assert: the call did not run on the closed state; it started a new session, and only
	// after the close removed the Run's plugin trees, which the new session writes afresh.
	assert_eq!(pod.starts.lock().unwrap().len(), 2);
	assert_eq!(pod.stopped.lock().unwrap().len(), 1);
	let commands = pod.commands.lock().unwrap().clone();
	let removed = commands
		.iter()
		.position(|command| {
			*command == format!("rm -rf -- '{}'", stdio_session::run_plugins(run()))
		})
		.unwrap();
	let rewritten = commands
		.iter()
		.rposition(|command| command.contains("mkdir"))
		.unwrap();
	assert!(removed < rewritten, "{commands:?}");
	let fresh = sessions.runs.lock().unwrap()[&run()].clone();
	assert!(!Arc::ptr_eq(&fresh, &state));
	drop(bound);
}

#[tokio::test]
async fn a_session_whose_pod_was_replaced_is_accounted_for_by_the_runs_stop() {
	// Arrange: a call's answer is lost, and the stop by id cannot confirm the session's end
	// because its Pod was replaced.
	let (pod, host, sessions, bound) = setup();
	list_of(bound.as_ref(), run(), &server(), &node())
		.await
		.unwrap();
	*pod.stop_fails.lock().unwrap() = true;
	pod.answer(Err(ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::McpCallFailed,
		message: "MCP call outcome is unknown".into(),
		call: None,
	}));
	let lost = call_of(
		bound.as_ref(),
		run(),
		&server(),
		&node(),
		"search",
		&digest(),
		json!({}),
		"k1",
	)
	.await;
	assert!(matches!(lost, Err(Error::Upstream(_))));
	for _ in 0..2 {
		pod.refusals.lock().unwrap().push_back(CommandRefusal {
			refused: false,
			status: Some("interrupted".into()),
		});
	}

	// Act
	let tools = list_of(bound.as_ref(), run(), &server(), &node()).await;
	close_of(&sessions, run()).await;

	// Assert: the Runner's stop of the Run's sessions confirmed it, so a new session started
	// and the close saved the plugin data.
	assert!(tools.is_ok(), "{tools:?}");
	assert_eq!(pod.starts.lock().unwrap().len(), 2);
	assert!(!pod.run_stops.lock().unwrap().is_empty());
	assert_eq!(*host.saves.lock().unwrap(), 1);
}

#[tokio::test]
async fn run_wide_recovery_reopens_a_sibling_session_it_stopped() {
	let (pod, _, _, bound) = setup();
	let first = server();
	let second = PluginServer {
		server: ServerName::try_from("other".to_owned()).unwrap(),
		..server()
	};
	list_of(bound.as_ref(), run(), &first, &node())
		.await
		.unwrap();

	*pod.start_outcome.lock().unwrap() = Some(Some(ExecutionPodError::Transport(Error::upstream(
		crate::upstream::Service::Runner,
		"start session",
		"connection reset",
	))));
	*pod.stop_fails.lock().unwrap() = true;
	for _ in 0..2 {
		pod.refusals.lock().unwrap().push_back(CommandRefusal {
			refused: false,
			status: Some("interrupted".into()),
		});
	}
	assert!(
		list_of(bound.as_ref(), run(), &second, &node())
			.await
			.is_err()
	);
	assert_eq!(
		list_of(bound.as_ref(), run(), &second, &node())
			.await
			.unwrap()[0]
			.name,
		"search"
	);
	assert_eq!(
		list_of(bound.as_ref(), run(), &first, &node())
			.await
			.unwrap()[0]
			.name,
		"search"
	);

	assert_eq!(*pod.run_stops.lock().unwrap(), [run().to_string()]);
	assert_eq!(pod.starts.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn a_saved_plugin_snapshot_survives_a_stale_placement() {
	use crate::capabilities::pod::tests::{Runtime, context};
	let runtime = Arc::new(Runtime::default());
	let pod = context(runtime.clone());
	let saved = vec![PluginFile {
		path: "state".into(),
		bytes: b"stored".to_vec(),
	}];
	let path = ".aidash/plugin-data/example";
	runtime.file(path, &stdio_session::pack_data(&saved));
	*runtime.stale.lock().unwrap() = 1;

	let loaded = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| read_layer_data(outside, &pod, path).await,
	))
	.await
	.unwrap();
	assert_eq!(loaded, Some(saved));
	assert_eq!(
		runtime.calls(),
		["file_manifest", "ensure", "file_manifest", "file_read"]
	);
}

#[tokio::test]
async fn a_lost_live_plugin_area_cannot_replace_the_saved_version() {
	use crate::capabilities::pod::tests::{Runtime, context};
	let runtime = Arc::new(Runtime::default());
	let pod = context(runtime.clone());
	let (_, host, _, _) = setup();
	let storage: Arc<dyn StdioPluginHost> = host.clone();
	for refusal in [&runtime.stale, &runtime.unavailable] {
		*refusal.lock().unwrap() = 1;
		assert!(
			crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| {
					save_data(outside, &storage, &pod, run(), &server().plugin).await
				}
			))
			.await
			.is_err()
		);
	}
	assert_eq!(runtime.calls(), ["file_manifest", "file_manifest"]);
	assert_eq!(*host.saves.lock().unwrap(), 0);
}

fn changed(tool: &str) -> OutsideRefusal {
	OutsideRefusal::CapabilityChanged {
		tool: tool.to_owned(),
	}
}

fn assert_refused(result: &Result<Value>, expected: &OutsideRefusal) {
	assert!(
		matches!(result, Err(Error::ToolRefused(refusal)) if OutsideRefusal::named(refusal) == Some(expected)),
		"{result:?}"
	);
}

#[rstest::rstest]
#[case::internal_error(json!({"error": {"code": -32603, "message": "boom"}}), false, AgentStatus::Uncertain, "boom")]
#[case::other_error(json!({"error": {"code": -1, "message": "boom"}}), false, AgentStatus::Uncertain, "boom")]
#[case::no_code(json!({"error": {"message": "boom"}}), false, AgentStatus::Uncertain, "boom")]
#[case::no_message(json!({"error": {"code": -1}}), false, AgentStatus::Uncertain, "MCP error")]
#[case::repeatable(json!({"error": {"code": -32603, "message": "boom"}}), true, AgentStatus::Failed, "boom")]
#[case::invalid_params(json!({"error": {"code": -32602, "message": "boom"}}), false, AgentStatus::Failed, "boom")]
#[case::parse_error(json!({"error": {"code": -32700, "message": "boom"}}), false, AgentStatus::Failed, "boom")]
fn a_server_error_answer_quotes_the_server_and_says_whether_the_call_may_have_run(
	#[case] message: Value,
	#[case] replay_safe: bool,
	#[case] status: AgentStatus,
	#[case] words: &str,
) {
	// Act
	let receipt = call_result(message, replay_safe).unwrap();

	// Assert
	let result = AgentResult::from_transport(receipt);
	assert_eq!(result.status(), status);
	let error = result.explanation().expect("an error result");
	assert_eq!(error.code().as_str(), "tool_protocol_error");
	assert_eq!(error.quotes()[0].text(), words);
}
