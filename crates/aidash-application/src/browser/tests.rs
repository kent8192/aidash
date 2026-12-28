use super::*;
use crate::ports::capabilities::execution_pod::{
	BackgroundProcesses, BrowserState, BrowserStopped, ChangeLogChunk, CommandRequest,
	CommandResult, EgressCredential, ExecutionPodRuntime, ExecutionPodSettings, FileChunk,
	FileManifestRequest, FileManifestResult, FilePatchRequest, FilePatchResult, FileReadRequest,
	FileSearchRequest, FileSearchResult, FileWriteRequest, FileWriteResult, LogChunk, LogRequest,
	McpCallRequest, McpCallResult, McpSession, McpStartRequest, PodReceipt, PreviewStartRequest,
	PreviewTarget, PythonSession, PythonStartRequest, Result as PodResult, RunStopReason,
};
use aidash_domain::capabilities::faults::PodCause;
use aidash_domain::tool::ReceiptRefusal;
use std::collections::VecDeque;

fn run() -> Uuid {
	Uuid::from_u128(7)
}

fn person() -> ActingPerson {
	ActingPerson {
		tenant: "acme".into(),
		person: "alice".into(),
	}
}

fn cookie(name: &str) -> Value {
	json!({"cookies": [{"name": name, "domain": "x.com", "path": "/", "value": "secret"}], "origins": []})
}

/// A Pod whose browser answers from a script.
#[derive(Default)]
struct Pod {
	calls: Mutex<Vec<String>>,
	starts: Mutex<Vec<BrowserStartRequest>>,
	forwarded: Mutex<Vec<BrowserCallRequest>>,
	withdrawn: Mutex<bool>,
	withdraw_on_send: Mutex<bool>,
	answers: Mutex<VecDeque<PodResult<BrowserCallResult>>>,
	/// What the browser holds now: read by `browser_state` and returned by `browser_stop`.
	state: Mutex<Option<Value>>,
	stop_fails: Mutex<bool>,
}

impl Pod {
	fn call(&self, name: &str) {
		self.calls.lock().unwrap().push(name.into());
	}
	fn calls(&self) -> Vec<String> {
		self.calls.lock().unwrap().clone()
	}
}

fn gone() -> ExecutionPodError {
	ExecutionPodError::Remote {
		code: ExecutionPodErrorCode::BrowserNotStarted,
		message: "no browser".into(),
		call: None,
	}
}

#[async_trait]
impl ExecutionPodRuntime for Pod {
	async fn ensure(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &ExecutionPodSettings,
	) -> PodResult<PodReceipt> {
		self.call("ensure");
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
	async fn browser_start(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &BrowserStartRequest,
	) -> PodResult<BrowserStarted> {
		self.call("browser_start");
		self.starts.lock().unwrap().push(request.clone());
		Ok(BrowserStarted {
			handover_port: 6080,
			handover_token: "screen-token".into(),
			display: ":99".into(),
		})
	}
	async fn browser_call(
		&self,
		_outside: &mut crate::OutsideTx,
		request: &BrowserCallRequest,
	) -> PodResult<BrowserCallResult> {
		self.call("browser_call");
		self.forwarded.lock().unwrap().push(request.clone());
		if *self.withdraw_on_send.lock().unwrap() {
			*self.withdrawn.lock().unwrap() = true;
		}
		self.answers.lock().unwrap().pop_front().unwrap_or_else(|| {
			Ok(BrowserCallResult {
				content: vec![json!({"type": "text", "text": "ok"})],
				is_error: false,
			})
		})
	}
	async fn browser_state(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
	) -> PodResult<BrowserState> {
		self.call("browser_state");
		Ok(BrowserState {
			storage_state: self.state.lock().unwrap().clone().expect("a state"),
		})
	}
	async fn browser_stop(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
	) -> PodResult<BrowserStopped> {
		self.call("browser_stop");
		if *self.stop_fails.lock().unwrap() {
			return Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::StopFailed,
				message: "still running".into(),
				call: None,
			});
		}
		Ok(BrowserStopped {
			storage_state: self.state.lock().unwrap().clone(),
		})
	}
	async fn execute(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &CommandRequest,
	) -> PodResult<CommandResult> {
		unimplemented!()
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
		_: RunStopReason,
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
		_: &FileReadRequest,
	) -> PodResult<FileChunk> {
		unimplemented!()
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
		_: &FileWriteRequest,
	) -> PodResult<FileWriteResult> {
		unimplemented!()
	}
	async fn file_manifest(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &FileManifestRequest,
	) -> PodResult<FileManifestResult> {
		unimplemented!()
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

/// A Saved Site Sign-in store in memory; what it holds is what `save` was last given.
#[derive(Default)]
struct Signins {
	stored: Mutex<Option<Value>>,
	loads: Mutex<usize>,
	/// The `loaded` baseline of each save.
	baselines: Mutex<Vec<Option<Value>>>,
}

#[async_trait]
impl SiteSignins for Signins {
	async fn load(
		&self,
		_outside: &mut crate::OutsideTx,
		tenant: &str,
		person: &str,
	) -> Result<Option<Value>> {
		assert_eq!((tenant, person), ("acme", "alice"));
		*self.loads.lock().unwrap() += 1;
		Ok(self.stored.lock().unwrap().clone())
	}
	async fn save(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: &str,
		loaded: Option<&Value>,
		current: &Value,
	) -> Result<()> {
		self.baselines.lock().unwrap().push(loaded.cloned());
		*self.stored.lock().unwrap() = Some(current.clone());
		Ok(())
	}
}

struct Host {
	pod: Arc<Pod>,
	person: Option<ActingPerson>,
	signins: Arc<Signins>,
	credential: String,
	admitted: Mutex<Vec<String>>,
	requests: Mutex<Vec<(String, String, String)>>,
}

impl Host {
	fn new(pod: &Arc<Pod>, signins: &Arc<Signins>) -> Arc<Self> {
		Arc::new(Self {
			pod: pod.clone(),
			person: Some(person()),
			signins: signins.clone(),
			credential: "browser-credential".into(),
			admitted: Mutex::default(),
			requests: Mutex::default(),
		})
	}
}

#[async_trait]
impl BrowserHost for Host {
	async fn pod(&self, _: &mut crate::OutsideTx) -> Result<Option<PodContext>> {
		Ok(Some(PodContext {
			admission: None,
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
			browser_credential: self.credential.clone(),
		}))
	}
	async fn admit_call(&self, outside: &mut crate::OutsideTx, tool: &str) -> Result<()> {
		self.admitted.lock().unwrap().push(tool.into());
		self.recheck_call(outside, tool).await
	}
	async fn recheck_call(&self, _: &mut crate::OutsideTx, _: &str) -> Result<()> {
		if *self.pod.withdrawn.lock().unwrap() {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
		Ok(())
	}
	async fn acting_person(&self, _: &mut crate::OutsideTx) -> Result<Option<ActingPerson>> {
		Ok(self.person.clone())
	}
	fn site_signins(&self) -> Option<Arc<dyn SiteSignins>> {
		Some(self.signins.clone())
	}
	async fn human_request(&self, kind: &str, prompt: &str, key: &str) -> Result<HumanRequest> {
		self.requests
			.lock()
			.unwrap()
			.push((kind.into(), prompt.into(), key.into()));
		Ok(HumanRequest {
			answered_by: None,
			id: Uuid::from_u128(1),
			thread_id: Uuid::from_u128(2),
			run_id: run(),
			kind: kind.into(),
			prompt: prompt.into(),
			response: None,
			created_at: chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
			answer_by: None,
		})
	}
}

fn setup() -> (Arc<Pod>, Arc<Signins>, Arc<Host>, BrowserSessions) {
	let pod = Arc::new(Pod::default());
	let signins = Arc::new(Signins::default());
	let host = Host::new(&pod, &signins);
	(pod, signins, host, BrowserSessions::default())
}

async fn call(
	sessions: &BrowserSessions,
	host: &Arc<Host>,
	tool: &str,
	input: Value,
) -> Result<Value> {
	let run = run();
	let host = host.clone();
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async move |outside| {
			sessions
				.invoke(outside, run, host, tool, input, "key")
				.await
		},
	))
	.await
}

async fn close_browser(sessions: &BrowserSessions, run: Uuid) {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| sessions.close(outside, run).await,
	))
	.await
}

#[tokio::test]
async fn the_first_call_starts_the_browser_with_the_person_sign_in_and_later_calls_only_forward() {
	// Arrange
	let (pod, signins, host, sessions) = setup();
	*signins.stored.lock().unwrap() = Some(cookie("sid"));

	// Act
	let first = call(
		&sessions,
		&host,
		"browser_navigate",
		json!({"url": "https://x.com"}),
	)
	.await;
	let second = call(&sessions, &host, "browser_snapshot", json!({})).await;

	// Assert
	assert_eq!(
		first.unwrap(),
		json!({"content": [{"type": "text", "text": "ok"}]})
	);
	assert!(second.is_ok());
	assert_eq!(
		pod.calls(),
		["ensure", "browser_start", "browser_call", "browser_call"]
	);
	let start = pod.starts.lock().unwrap()[0].clone();
	assert_eq!(start.proxy_credential, "browser-credential");
	assert_eq!(start.scratch_space_id, "space");
	assert_eq!(start.run_id, run().to_string());
	// The Runner only accepts a canonical UUID as a command id.
	let operation = Uuid::parse_str(&start.operation_id).expect("a UUID operation id");
	assert_eq!(operation.to_string(), start.operation_id);
	assert_eq!(start.storage_state, Some(cookie("sid")));
	assert_eq!(*signins.loads.lock().unwrap(), 1);
	let forwarded = pod.forwarded.lock().unwrap().clone();
	assert_eq!(forwarded[0].tool, "browser_navigate");
	assert_eq!(forwarded[0].arguments, json!({"url": "https://x.com"}));
	assert_eq!(
		*host.admitted.lock().unwrap(),
		["browser_navigate", "browser_snapshot"]
	);
}

#[tokio::test]
async fn a_warm_browser_checks_authority_after_the_queue_and_before_returning_content() {
	let (pod, _, host, sessions) = setup();
	call(&sessions, &host, "browser_snapshot", json!({}))
		.await
		.unwrap();
	let session = sessions.runs.lock().unwrap()[&run()].clone();
	let held = session.lock().await;
	let queued = call(&sessions, &host, "browser_click", json!({"target":"e1"}));
	tokio::pin!(queued);
	tokio::select! {
		biased;
		_ = &mut queued => panic!("call bypassed the session lock"),
		_ = tokio::task::yield_now() => {}
	}
	assert_eq!(host.admitted.lock().unwrap().len(), 2);
	*pod.withdrawn.lock().unwrap() = true;
	drop(held);
	assert!(matches!(queued.await, Err(Error::ForbiddenBecause(_))));
	assert_eq!(pod.forwarded.lock().unwrap().len(), 1);

	*pod.withdrawn.lock().unwrap() = false;
	*pod.withdraw_on_send.lock().unwrap() = true;
	let sent = call(&sessions, &host, "browser_click", json!({"target":"e2"})).await;
	assert!(matches!(sent, Err(Error::Upstream(_))));
	assert_eq!(pod.forwarded.lock().unwrap().len(), 2);
	assert_eq!(pod.starts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_run_without_a_person_loads_and_saves_nothing() {
	// Arrange
	let (pod, signins, _, sessions) = setup();
	let host = Arc::new(Host {
		person: None,
		..Arc::try_unwrap(Host::new(&pod, &signins)).ok().unwrap()
	});
	*pod.state.lock().unwrap() = Some(cookie("sid"));

	// Act
	call(&sessions, &host, "browser_snapshot", json!({}))
		.await
		.unwrap();
	close_browser(&sessions, run()).await;

	// Assert
	assert_eq!(pod.starts.lock().unwrap()[0].storage_state, None);
	assert_eq!(*signins.loads.lock().unwrap(), 0);
	assert!(signins.baselines.lock().unwrap().is_empty());
	assert_eq!(pod.calls().last().unwrap(), "browser_stop");
}

#[tokio::test]
async fn closing_stops_the_browser_and_saves_its_state_against_what_was_loaded() {
	// Arrange
	let (pod, signins, host, sessions) = setup();
	*signins.stored.lock().unwrap() = Some(cookie("old"));
	call(&sessions, &host, "browser_snapshot", json!({}))
		.await
		.unwrap();
	*pod.state.lock().unwrap() = Some(cookie("new"));

	// Act
	close_browser(&sessions, run()).await;
	close_browser(&sessions, run()).await;

	// Assert
	assert_eq!(*signins.stored.lock().unwrap(), Some(cookie("new")));
	assert_eq!(*signins.baselines.lock().unwrap(), [Some(cookie("old"))]);
	assert_eq!(
		pod.calls()
			.iter()
			.filter(|call| *call == "browser_stop")
			.count(),
		1
	);
	// A later call after the Run's close starts a fresh browser.
	call(&sessions, &host, "browser_snapshot", json!({}))
		.await
		.unwrap();
	let starts = pod.starts.lock().unwrap().clone();
	assert_eq!(starts.len(), 2);
	// A restart is a new Runner command, never the ended one again.
	assert_ne!(starts[0].operation_id, starts[1].operation_id);
	assert!(Uuid::parse_str(&starts[1].operation_id).is_ok());
}

#[tokio::test]
async fn an_unconfirmed_stop_keeps_the_session_for_a_later_close() {
	// Arrange
	let (pod, signins, host, sessions) = setup();
	call(&sessions, &host, "browser_snapshot", json!({}))
		.await
		.unwrap();
	*pod.state.lock().unwrap() = Some(cookie("new"));
	*pod.stop_fails.lock().unwrap() = true;

	// Act
	close_browser(&sessions, run()).await;
	*pod.stop_fails.lock().unwrap() = false;
	close_browser(&sessions, run()).await;

	// Assert
	assert_eq!(
		pod.calls()
			.iter()
			.filter(|call| *call == "browser_stop")
			.count(),
		2
	);
	assert_eq!(*signins.stored.lock().unwrap(), Some(cookie("new")));
}

#[tokio::test]
async fn a_handover_asks_the_person_with_the_screen_token_and_saves_the_state_when_it_ends() {
	// Arrange
	let (pod, signins, host, sessions) = setup();
	*signins.stored.lock().unwrap() = Some(cookie("old"));

	// Act
	let output = call(
		&sessions,
		&host,
		"browser_handover",
		json!({"reason": " X にログインしてください "}),
	)
	.await
	.unwrap();
	*pod.state.lock().unwrap() = Some(cookie("signed-in"));
	call(&sessions, &host, "browser_snapshot", json!({}))
		.await
		.unwrap();
	close_browser(&sessions, run()).await;

	// Assert
	let requests = host.requests.lock().unwrap().clone();
	assert_eq!(requests.len(), 1);
	assert_eq!(requests[0].0, HANDOVER_REQUEST_KIND);
	assert_eq!(requests[0].2, "key");
	let prompt: HandoverPrompt = serde_json::from_str(&requests[0].1).unwrap();
	assert_eq!(
		prompt,
		HandoverPrompt {
			reason: "X にログインしてください".into(),
			run_id: run().to_string(),
			scratch_space_id: "space".into(),
			screen_token: "screen-token".into(),
		}
	);
	assert_eq!(output["human_request_id"], json!(Uuid::from_u128(1)));
	assert_eq!(output["kind"], HANDOVER_REQUEST_KIND);
	assert_eq!(
		output["handover_answer_by"],
		chrono::DateTime::from_timestamp(1_800_000_000 + HANDOVER_SECONDS, 0)
			.unwrap()
			.to_rfc3339()
	);
	// The state was read and saved before the next call; the close saved against that.
	assert_eq!(
		pod.calls(),
		[
			"ensure",
			"browser_start",
			"browser_state",
			"browser_call",
			"browser_stop"
		]
	);
	assert_eq!(
		*signins.baselines.lock().unwrap(),
		[Some(cookie("old")), Some(cookie("signed-in"))]
	);
	// The screen token is not in what the model reads.
	assert!(!output.to_string().contains("screen-token"));
}

#[tokio::test]
async fn a_handover_reason_is_checked_before_anything_starts() {
	// Arrange
	let (pod, _, host, sessions) = setup();

	// Act
	let empty = call(&sessions, &host, "browser_handover", json!({"reason": " "})).await;
	let missing = call(&sessions, &host, "browser_handover", json!({})).await;

	// Assert
	assert!(matches!(empty, Err(Error::Domain(_) | Error::Invalid(_))));
	assert!(missing.is_err());
	assert!(pod.calls().is_empty());
	assert!(host.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_pod_that_lost_the_browser_is_started_again_by_the_next_call() {
	// Arrange
	let (pod, _, host, sessions) = setup();
	call(&sessions, &host, "browser_snapshot", json!({}))
		.await
		.unwrap();
	pod.answers.lock().unwrap().push_back(Err(gone()));

	// Act
	let lost = call(&sessions, &host, "browser_click", json!({"target": "e1"})).await;
	let again = call(&sessions, &host, "browser_click", json!({"target": "e1"})).await;

	// Assert
	assert!(matches!(lost, Err(Error::ToolNotDelivered { .. })));
	assert!(again.is_ok());
	assert_eq!(pod.starts.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_lost_answer_is_not_sent_again_and_other_runner_errors_name_their_code() {
	// Arrange
	let (pod, _, host, sessions) = setup();
	pod.answers.lock().unwrap().extend([
		Err(ExecutionPodError::Transport(Error::upstream(
			crate::upstream::Service::Runner,
			"call browser",
			"reset",
		))),
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::InvalidRequest,
			message: "bad tool".into(),
			call: None,
		}),
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::Timeout,
			message: "slow".into(),
			call: None,
		}),
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::BrowserCallFailed,
			message: "The browser call outcome is unknown".into(),
			call: None,
		}),
	]);

	// Act
	let lost = call(&sessions, &host, "browser_click", json!({"target": "e1"})).await;
	let invalid = call(&sessions, &host, "browser_click", json!({"target": "e1"})).await;
	let timeout = call(&sessions, &host, "browser_click", json!({"target": "e1"})).await;
	let unknown = call(&sessions, &host, "browser_click", json!({"target": "e1"})).await;

	// Assert
	assert!(matches!(lost, Err(Error::Upstream(_))));
	assert!(matches!(
		&invalid,
		Err(error) if error.pod_fault()
			== Some(&PodFault::BrowserRequestInvalid { words: "bad tool".into() })
	));
	// The browser ran the call, so this is a `failed` receipt that names why.
	let timeout = timeout.unwrap();
	assert_eq!(timeout["status"], "failed", "{timeout}");
	assert!(
		matches!(
			serde_json::from_value(timeout["refusal"].clone()),
			Ok(ReceiptRefusal::Pod(PodCause::Ended(PodEnd::BrowserError { ref code, .. })))
				if code == "timeout"
		),
		"{timeout}"
	);
	// The Runner sent the call but cannot say whether it ran: uncertain, not a tool error.
	assert!(
		matches!(&unknown, Err(Error::Upstream(f)) if f.to_string().starts_with("BROWSER_OUTCOME_UNKNOWN"))
	);
	assert_eq!(pod.forwarded.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn a_deployment_without_a_browser_credential_refuses_before_starting() {
	// Arrange
	let (pod, signins, _, sessions) = setup();
	let host = Arc::new(Host {
		credential: String::new(),
		..Arc::try_unwrap(Host::new(&pod, &signins)).ok().unwrap()
	});

	// Act
	let result = call(&sessions, &host, "browser_snapshot", json!({})).await;

	// Assert
	assert!(
		matches!(result, Err(error) if error.pod_fault() == Some(&PodFault::BrowserUnavailable))
	);
	assert!(pod.calls().is_empty());
}

#[tokio::test]
async fn only_browser_tools_are_run() {
	let (_, _, host, sessions) = setup();
	assert!(call(&sessions, &host, "shell", json!({})).await.is_err());
	assert!(
		call(&sessions, &host, "browser_evaluate", json!({}))
			.await
			.is_err()
	);
	assert!(
		call(&sessions, &host, "browser_click", json!("x"))
			.await
			.is_err()
	);
}

#[test]
fn images_are_not_sent_to_the_model_and_long_pages_are_cut() {
	let result = call_result(BrowserCallResult {
		content: vec![
			json!({"type": "image", "mimeType": "image/png", "data": "AAAA"}),
			json!({"type": "text", "text": "a".repeat(MAX_RESULT_CHARS + 5)}),
			json!({"type": "resource"}),
		],
		is_error: true,
	});
	assert_eq!(result["is_error"], true);
	let content = result["content"].as_array().unwrap();
	assert!(content[0]["text"].as_str().unwrap().contains("image/png"));
	assert!(!result.to_string().contains("AAAA"));
	assert!(content[1]["text"].as_str().unwrap().contains("[truncated"));
	assert!(content[2]["text"].as_str().unwrap().contains("unsupported"));
}

#[test]
fn requests_with_a_state_or_a_credential_do_not_print_them() {
	let start = BrowserStartRequest {
		operation_id: "op".into(),
		scratch_space_id: "space".into(),
		run_id: "run".into(),
		proxy_credential: "browser-credential".into(),
		storage_state: Some(cookie("sid")),
	};
	for printed in [
		format!("{start:?}"),
		format!(
			"{:?}",
			BrowserState {
				storage_state: cookie("sid")
			}
		),
		format!(
			"{:?}",
			BrowserStopped {
				storage_state: Some(cookie("sid"))
			}
		),
		format!(
			"{:?}",
			BrowserStarted {
				handover_port: 6080,
				handover_token: "screen-token".into(),
				display: ":99".into()
			}
		),
	] {
		assert!(!printed.contains("secret") && !printed.contains("browser-credential"));
		assert!(!printed.contains("screen-token"));
	}
}

#[test]
fn every_browser_tool_is_declared_once_with_an_object_schema() {
	let specifications = specifications();
	let names: Vec<_> = specifications
		.iter()
		.map(|(name, _, _)| name.as_str())
		.collect();
	let expected: Vec<_> = browser::FORWARDED_TOOLS
		.iter()
		.copied()
		.chain([HANDOVER_TOOL])
		.collect();
	assert_eq!(names, expected);
	for (name, description, schema) in &specifications {
		assert!(!description.is_empty(), "{name}");
		assert_eq!(schema["type"], "object", "{name}");
		assert_eq!(schema["additionalProperties"], false, "{name}");
		assert!(schema.get("$schema").is_none(), "{name}");
	}
	let handover = &specifications[specifications.len() - 1];
	assert!(handover.1.contains("30 minutes"));
	assert_eq!(handover.2["required"], json!(["reason"]));
	// The screenshot's `scale` has a default, so a model need not send it.
	let screenshot = specifications
		.iter()
		.find(|(name, _, _)| name == "browser_take_screenshot")
		.unwrap();
	assert!(screenshot.2.get("required").is_none());
	// Where a model starts, it is told what to do with keys and when to hand over.
	for name in ["browser_navigate", "browser_snapshot"] {
		let text = &specifications.iter().find(|(n, _, _)| n == name).unwrap().1;
		assert!(
			text.contains("Tenant Secret") && text.contains("browser_handover"),
			"{name}"
		);
	}
	assert_eq!(PINNED_VERSION, "0.0.86");
}

#[test]
fn the_sandboxed_group_offers_exactly_the_browser_tools() {
	let (_, operations) = crate::registry::system::packages::SANDBOXED_GROUPS
		.iter()
		.find(|(name, _)| *name == browser::GROUP)
		.expect("the browser group");
	let expected: Vec<_> = browser::FORWARDED_TOOLS
		.iter()
		.copied()
		.chain([HANDOVER_TOOL])
		.collect();
	assert_eq!(*operations, expected);
}
