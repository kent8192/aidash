//! Files, sessions, browsers and previews inside a Task Pod. Session ownership
//! stays in the command journal. Only the guest runs Python.
use crate::{
	Controller, GuestControl, Reply, bad,
	execution_pod::Start,
	journal::{read, save},
	kube_transport::{Exec, Outcome},
	refusal,
	refusal::unwritten,
	task_pods::{Bound, Gate},
	unavailable,
};
use aidash_runner_proof::request_identity;
use aidash_runner_protocol::{
	BrowserCallRequest, BrowserCallResult, BrowserStartRequest, BrowserStarted, BrowserState,
	BrowserStopped, CommandRequest, CommandResult, EgressCredential, ExecutionPodErrorCode as Code,
	FileChunk, FileManifestRequest, FileManifestResult, FilePatchRequest, FilePatchResult,
	FileReadRequest, FileSearchRequest, FileSearchResult, FileWriteRequest, FileWriteResult,
	McpCallRequest, McpCallResult, McpSession, McpStartRequest, PreviewStartRequest, PreviewTarget,
	PythonSession, PythonStartRequest,
	task::{
		Address, BrowserRequest, ClearStatus, ClearThread, Cleared, McpReply, OperationRequest,
		RunRequest, SpaceRequest, Stopped, TaskRequest, ThreadWipeProbe, Usage,
	},
};
use axum::http::StatusCode;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{FutureExt, future::BoxFuture};
use serde::de::DeserializeOwned;
use serde_json::{Value as V, json};
use std::{path::Path, time::Duration};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

const PYTHON: &str = include_str!("../../../python_session.py");
/// How long a request waits until its browser is proven to have ended.
const BROWSER_STOP: Duration = Duration::from_secs(5);
const HELPER: &str = "/.aidash-helpers/aidash-pod-helper";
/// A forwarded browser call may wait for its page this long.
const BROWSER_CALL_SECONDS: u64 = 120;

fn text(s: &str) -> Reply<&str> {
	if s.contains('\0') {
		return Err(bad());
	}
	Ok(s)
}
fn operation(s: &str) -> Reply<&str> {
	if !Uuid::parse_str(s).is_ok_and(|u| u.to_string() == s) {
		return Err(bad());
	}
	Ok(s)
}
fn browser_run(run: &str) -> Reply<&str> {
	if !(1..=64).contains(&run.len())
		|| !run
			.bytes()
			.all(|x| x.is_ascii_alphanumeric() || b"_-".contains(&x))
	{
		return Err(bad());
	}
	Ok(run)
}
fn quote(s: &str) -> String {
	format!("'{}'", s.replace('\'', "'\"'\"'"))
}
fn failure(code: Code) -> crate::Failure {
	refusal(
		StatusCode::CONFLICT,
		code,
		"Guest operation could not be confirmed",
	)
}
fn load(path: &Path) -> Reply<Option<V>> {
	match read(path) {
		Ok(v) => Ok(Some(v)),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
		_ => Err(unavailable()),
	}
}
fn store(path: &Path, v: &V) -> Reply<()> {
	save(path, v).map_err(unwritten)
}
fn seconds(named: u32, max: u32) -> Reply<u64> {
	if !(1..=max).contains(&named) {
		return Err(bad());
	}
	Ok(named.into())
}
/// The answer of a guest program, in the shape the server expects.
fn typed<T: DeserializeOwned>(answer: V, otherwise: Code) -> Reply<T> {
	serde_json::from_value(answer).map_err(|_| failure(otherwise))
}
pub(crate) struct Target<'a> {
	controller: &'a Controller,
	pod: String,
	uid: String,
	ip: String,
	docker: bool,
}
impl Target<'_> {
	async fn exec(&self, args: &[&str], input: Vec<u8>, deadline: u64) -> Reply<V> {
		let pod = self
			.controller
			.kube
			.get(&self.pod)
			.await
			.map_err(|_| unavailable())?
			.ok_or_else(unavailable)?;
		if pod.metadata.uid.as_ref() != Some(&self.uid) || pod.metadata.deletion_timestamp.is_some()
		{
			return Err(failure(Code::PodInterrupted));
		}
		let result = self
			.controller
			.kube
			.exec(Exec {
				pod: self.pod.clone(),
				container: "execution".into(),
				command: self.controller.fence_exec(
					std::iter::once(HELPER)
						.chain(args.iter().copied())
						.map(String::from)
						.collect(),
				)?,
				input,
				cap: 16 << 20,
				deadline: Duration::from_secs(deadline),
			})
			.await;
		if result.stdout.truncated
			|| !matches!(result.outcome,Outcome::Remote(s) if s.status.as_deref()==Some("Success"))
		{
			return Err(unavailable());
		}
		if result.stdout.data.is_empty() {
			return Ok(V::Null);
		}
		serde_json::from_slice(&result.stdout.data).map_err(|_| unavailable())
	}
	async fn client(&self, args: &[&str], input: V, deadline: u64) -> Reply<V> {
		let mut cmd = vec![
			"guest-exec",
			if self.docker { "docker" } else { "normal" },
			"/scratch-system/image-root/rootfs",
			".",
		];
		cmd.extend_from_slice(args);
		let mut data = vec![];
		if !input.is_null() {
			data = input.to_string().into_bytes();
			if data.len() > 4 << 20 {
				return Err(bad());
			}
			data.push(b'\n')
		}
		self.exec(&cmd, data, deadline).await
	}
	async fn browser(&self, run: &str, action: &str, timeout: Option<u64>, input: V) -> Reply<V> {
		let mut cmd = vec![crate::SANDBOX_TOOLS, "browser", "ctl", action, run];
		let t = timeout.unwrap_or(75).to_string();
		if timeout.is_some() {
			cmd.push(&t)
		}
		self.client(&cmd, input, timeout.unwrap_or(75) + 15).await
	}
	async fn port(&self, port: &str, host: &str) -> Reply<bool> {
		let r = self
			.exec(&["port-check", &self.uid, port, host], vec![], 5)
			.await?;
		r["ready"].as_bool().ok_or_else(unavailable)
	}
}

/// A session, browser or preview that has a process of its own.
struct Session<'a> {
	kind: &'static str,
	operation: &'a str,
	run: &'a str,
	code: String,
	cwd: Option<String>,
	credential: Option<EgressCredential>,
}

impl Bound {
	/// The running Pod, once `pods/ensure` proved its sandbox.
	pub(crate) async fn target(&self) -> Reply<Target<'_>> {
		let p = self
			.scope
			.kube
			.get(&self.pod)
			.await
			.map_err(|_| unavailable())?
			.ok_or_else(unavailable)?;
		let uid = p.metadata.uid.ok_or_else(unavailable)?;
		let status = p.status.ok_or_else(unavailable)?;
		if status.phase.as_deref() != Some("Running") {
			return Err(unavailable());
		}
		let record = read(&self.scope.space_file(&self.pod)).map_err(|_| unavailable())?;
		if record["pod_uid"] != uid
			|| record["admitted"] != true
			|| record["unconfirmed_stop"] == true
		{
			return Err(failure(Code::AdmissionUnverified));
		}
		Ok(Target {
			controller: &self.scope,
			pod: self.pod.clone(),
			uid,
			ip: status.pod_ip.unwrap_or_default(),
			docker: record["docker_enabled"] == true,
		})
	}
	/// One call at a time starts, uses or stops what a Run holds in its Pod.
	fn run_lock(&self, run: &str) -> Reply<std::sync::Arc<tokio::sync::Mutex<()>>> {
		self.scope
			.session_lock(format!("{}:{}", self.allocation, text(run)?))
	}
	/// The state file of a Run's Python session, and the fence beside it that
	/// refuses a new one.
	fn python_files(&self, run: &str) -> (std::path::PathBuf, std::path::PathBuf) {
		let fence = self.scope.run_fence(&self.allocation, run);
		(fence.with_extension("json"), fence)
	}
	async fn start(&self, session: Session<'_>) -> Reply<CommandResult> {
		let Session {
			kind,
			operation,
			run,
			code,
			cwd,
			credential,
		} = session;
		let request = CommandRequest {
			operation_id: operation.into(),
			scratch_space_id: self.allocation.clone(),
			run_id: run.into(),
			code: aidash_runner_protocol::CommandCode::Script(code),
			expected_session_id: None,
			duty_thread_id: None,
			cwd: Some(cwd.unwrap_or_else(|| ".".into())),
			timeout_seconds: None,
			background: true,
			notify_on_exit: false,
			proxy_credential: credential,
			inspect_downloads: false,
		};
		let start = Start {
			kind,
			client_digest: None,
			session: None,
			staged: None,
		};
		self.submit(request, start).await
	}
	/// The journal record of a session that still serves calls.
	fn session(&self, operation: &str, kind: &str, target: &Target<'_>) -> Reply<V> {
		let r = self.scope.record(operation).map_err(|_| unavailable())?;
		if r["pod_uid"] != target.uid
			|| r["kind"] != kind
			|| r["interpreter_stopping"] == true
			|| !matches!(r["status"].as_str(), Some("queued" | "running"))
		{
			return Err(failure(Code::SessionInterrupted));
		}
		Ok(r)
	}
	/// Run a file operation of the helper on the Task Layer of the running Pod.
	pub(crate) async fn files<T: DeserializeOwned>(
		&self,
		operation: &str,
		request: &impl serde::Serialize,
	) -> Reply<T> {
		let target = self.target().await?;
		self.files_in(&target, operation, request).await
	}
	/// [`Self::files`] in a Pod the caller already checked, so the call reaches no other.
	async fn files_in<T: DeserializeOwned>(
		&self,
		target: &Target<'_>,
		operation: &str,
		request: &impl serde::Serialize,
	) -> Reply<T> {
		let mut request = json!(request);
		request["scratch_space_id"] = json!(self.allocation);
		let response = target
			.exec(
				&["files", operation, &target.uid],
				request.to_string().into_bytes(),
				45,
			)
			.await
			.map_err(|_| failure(Code::FileHelperFailed))?;
		if let Some(code) = response["error"]["code"].as_str() {
			return Err(failure(code.into()));
		}
		typed(response["result"].clone(), Code::FileHelperFailed)
	}
	/// A file operation of an Agent, which keeps the Pod active.
	async fn agent_files<T: DeserializeOwned>(
		&self,
		operation: &str,
		request: &impl serde::Serialize,
	) -> Reply<T> {
		let target = self.target().await?;
		{
			let _lock = self.scope.journal_lock.lock().await;
			self.scope.touch(&target.pod, &target.uid)?;
		}
		self.files(operation, request).await
	}
	/// A late session start must not recreate a link removed by suspension.
	async fn save_session(&self, path: &Path, value: &V) -> Reply<()> {
		let _lock = self.scope.journal_lock.lock().await;
		self.scope
			.require_running(self.scope.placement.as_ref().ok_or_else(bad)?)?;
		store(path, value)
	}
	/// The Python session of a Run, started when it has none.
	async fn python_session(
		&self,
		run: &str,
		expected: Option<Uuid>,
		credential: Option<EgressCredential>,
	) -> Reply<PythonSession> {
		let target = self.target().await?;
		let (path, _) = self.python_files(run);
		let mut prior = match load(&path)? {
			Some(record) => Some(typed::<PythonSession>(record, Code::PodUnavailable)?),
			None => None,
		};
		if let Some(session) = &prior
			&& self
				.session(&session.operation_id, "python_session", &target)
				.is_err()
		{
			let expired = self
				.scope
				.command_file(&session.operation_id)?
				.with_extension("expired");
			if expired.try_exists().map_err(|_| unavailable())? {
				// `expire_commands` never expires active or interrupted records,
				// so an expired session record is a cleanly ended interpreter.
				prior = None;
			} else {
				let r = self
					.scope
					.record(&session.operation_id)
					.map_err(|_| unavailable())?;
				let stopping = r["interpreter_stopping"] == true && r["terminal_at"].is_null();
				if r["pod_uid"] == target.uid && (r["status"] == "interrupted" || stopping) {
					return Err(failure(Code::SessionInterrupted));
				}
				prior = None;
			}
		}
		let expected = expected.map(|id| id.to_string());
		if expected.is_some() && prior.as_ref().map(|s| &s.operation_id) != expected.as_ref() {
			return Err(failure(Code::SessionReset));
		}
		if let Some(session) = prior {
			return Ok(session);
		}
		let operation = Uuid::new_v4().to_string();
		let socket = format!("/run/aidash/{operation}.sock");
		self.start(Session {
			kind: "python_session",
			operation: &operation,
			run,
			code: format!("exec python3 -I -c {} serve {socket}", quote(PYTHON)),
			// The interpreter resolves the directory of each cell from `/work`.
			cwd: None,
			credential,
		})
		.await?;
		let session = PythonSession {
			operation_id: operation,
			scratch_space_id: self.allocation.clone(),
			run_id: run.into(),
			socket_path: socket,
		};
		self.save_session(&path, &json!(session)).await?;
		Ok(session)
	}
	/// A Run may start Python until its sessions are stopped for good.
	fn python_open(&self, run: &str) -> Reply<()> {
		if text(run)?.is_empty() || run.len() > 256 {
			return Err(bad());
		}
		let (_, fence) = self.python_files(run);
		if fence.try_exists().map_err(|_| unavailable())? {
			return Err(failure(Code::CommandRefused));
		}
		Ok(())
	}
	async fn python_cell(&self, mut request: CommandRequest) -> Reply<CommandResult> {
		self.python_open(&request.run_id)?;
		let id = operation(&request.operation_id)?.to_owned();
		request.scratch_space_id.clone_from(&self.allocation);
		let digest = request_identity(&json!(request));
		{
			let _lock = self.scope.journal_lock.lock().await;
			self.scope.expire_commands()?;
			if let Some(old) = load(&self.scope.command_file(&id)?)? {
				if old["status"] == "refused" {
					return Err(failure(Code::CommandRefused));
				}
				if old["client_digest"] != digest || old["kind"] != "python_cell" {
					return Err(failure(Code::CommandConflict));
				}
				return self.reply(&old);
			}
			let expired = self.scope.command_file(&id)?.with_extension("expired");
			if let Some(old) = load(&expired)? {
				return Err(failure(if old["status"] == "refused" {
					Code::CommandRefused
				} else {
					Code::CommandConflict
				}));
			}
		}
		let aidash_runner_protocol::CommandCode::Script(code) = &request.code else {
			return Err(bad());
		};
		if text(code)?.len() > 65536 {
			return Err(bad());
		}
		let timeout = seconds(request.timeout_seconds.unwrap_or(600), 86400)?;
		let credential = request.proxy_credential.take();
		let session = self
			.python_session(&request.run_id, request.expected_session_id, credential)
			.await?;
		let cap = self.scope.config["output_bytes"]
			.as_u64()
			.unwrap_or(8388608);
		let limit = (cap.saturating_sub(4096) / 6).clamp(1, 8388608);
		request.code = aidash_runner_protocol::CommandCode::Script(format!(
			"python3 -I -c {} cell {} {timeout} {limit} {} {}",
			quote(PYTHON),
			quote(&session.socket_path),
			quote(&STANDARD.encode(code)),
			quote(&STANDARD.encode(request.cwd.as_deref().unwrap_or(".")))
		));
		request.background = false;
		let start = Start {
			kind: "python_cell",
			client_digest: Some(digest),
			session: Some(session.operation_id),
			staged: None,
		};
		self.submit(request, start).await
	}
	/// Wait until `ready` answers, and stop a session that did not get there.
	async fn await_session<'a, T>(
		&self,
		session: (&str, &'static str),
		target: &Target<'_>,
		limit: Duration,
		otherwise: Code,
		ready: impl Fn() -> BoxFuture<'a, Option<T>>,
	) -> Reply<T> {
		let (operation, kind) = session;
		let deadline = Instant::now() + limit;
		while Instant::now() < deadline && self.session(operation, kind, target).is_ok() {
			if let Some(answer) = ready().await {
				return Ok(answer);
			}
			sleep(Duration::from_millis(500)).await;
		}
		self.scope.stop_operation(operation, kind).await?;
		Err(failure(otherwise))
	}
	async fn start_mcp(&self, request: McpStartRequest) -> Reply<McpSession> {
		let id = operation(&request.operation_id)?;
		let target = self.target().await?;
		let dir = text(&request.plugin_data)?;
		let argument = |s: &String| !s.is_empty() && !s.contains('\0');
		if dir.split('/').any(|p| p == "..")
			|| (dir.starts_with('/') && dir != "/scratch" && !dir.starts_with("/scratch/"))
			|| request.command.is_empty()
			|| !request.command.iter().all(argument)
			|| request
				.env
				.iter()
				.any(|(k, v)| k.is_empty() || k.contains(['=', '\0']) || v.contains('\0'))
		{
			return Err(bad());
		}
		let socket = format!("/run/aidash/mcp-{id}.sock");
		let config = json!({
			"install": text(&request.install)?,
			"command": request.command,
			"env": request.env,
			"plugin_data": dir,
		});
		self.start(Session {
			kind: "mcp_session",
			operation: id,
			run: &request.run_id,
			code: format!(
				"exec {HELPER} mcp serve {socket} {}",
				quote(&config.to_string())
			),
			cwd: None,
			credential: request.proxy_credential.clone(),
		})
		.await?;
		self.await_session(
			(id, "mcp_session"),
			&target,
			Duration::from_secs(300),
			Code::McpStartFailed,
			|| {
				async {
					let ping = [HELPER, "mcp", "ping", &socket];
					let pong = target.client(&ping, V::Null, 5).await.ok()?;
					(pong["ready"] == true).then(|| McpSession {
						operation_id: id.into(),
					})
				}
				.boxed()
			},
		)
		.await
	}
	async fn start_preview(&self, request: PreviewStartRequest) -> Reply<PreviewTarget> {
		let id = operation(&request.operation_id)?;
		let target = self.target().await?;
		let ip = target
			.ip
			.parse::<std::net::IpAddr>()
			.map_err(|_| unavailable())?;
		if request.port == 0 || self.scope.config["preview_port"] != request.port {
			return Err(bad());
		}
		let port = request.port.to_string();
		if target.port(&port, "127.0.0.1").await? || target.port(&port, &target.ip).await? {
			return Err(failure(Code::PreviewStartFailed));
		}
		self.start(Session {
			kind: "preview",
			operation: id,
			run: &request.run_id,
			code: text(&request.code)?.to_owned(),
			cwd: request.cwd.clone(),
			credential: request.proxy_credential.clone(),
		})
		.await?;
		self.await_session(
			(id, "preview"),
			&target,
			Duration::from_secs(60),
			Code::PreviewStartFailed,
			|| {
				async {
					let ready = target.port(&port, &target.ip).await.unwrap_or(false);
					ready.then(|| PreviewTarget {
						operation_id: id.into(),
						address: std::net::SocketAddr::new(ip, request.port).to_string(),
					})
				}
				.boxed()
			},
		)
		.await
	}
	/// Stop a preview, or refuse one that has not started: its start may still
	/// be on the way.
	async fn stop_preview(&self, id: &str) -> Reply<CommandResult> {
		// Read both space state and command record atomically under `journal_lock`
		// (the Pod lock) so `stop_preview` can never combine a stale `suspend_pending=false`
		// with an unconfirmed `interrupted` record written mid-suspend (M2-2, M3-2).
		let path = self.scope.command_file(operation(id)?)?;
		let record = {
			let _lock = self.scope.journal_lock.lock().await;
			let space = load(&self.scope.space_file(&self.pod))?;
			let record = match load(&path)? {
				Some(record) => record,
				None => {
					if space.as_ref().is_some_and(|space| {
						space["suspend_pending"] == true || space["unconfirmed_stop"] == true
					}) {
						return Err(unavailable());
					}
					if load(&path.with_extension("expired"))?.is_some() {
						return Err(failure(Code::CommandNotFound));
					}
					let refused = json!({
						"operation_id": id,
						"kind": "preview",
						"status": "refused",
						"scratch_space_id": self.allocation,
						"terminal_at": chrono::Utc::now().timestamp(),
					});
					store(&path, &refused)?;
					refused
				}
			};
			if record["kind"] == "preview" && record["status"] == "interrupted" {
				if record["pod_stop_confirmed"] == true {
					return self.reply(&json!({
						"operation_id": id,
						"status": "stopped",
					}));
				}
				return Err(unavailable());
			}
			if space.as_ref().is_some_and(|space| {
				space["suspend_pending"] == true || space["unconfirmed_stop"] == true
			}) {
				return Err(unavailable());
			}
			record
		};
		if record["kind"] == "preview" && record["status"] == "refused" {
			return self.reply(&json!({
				"operation_id": id,
				"status": "cancelled",
				"outcome": "not_started",
			}));
		}
		self.reply(&self.scope.stop_operation(id, "preview").await?)
	}
}

/// The Agent Browser of one Run: the session it runs in, and where its screen
/// is served once it is ready.
struct Browser<'a> {
	at: &'a Bound,
	run: &'a str,
	link: std::path::PathBuf,
}
impl Bound {
	fn browser<'a>(&'a self, run: &'a str) -> Reply<Browser<'a>> {
		let run = browser_run(run)?;
		Ok(Browser {
			at: self,
			run,
			link: self
				.scope
				.root
				.join("browser-runs")
				.join(format!("{run}.json")),
		})
	}
}
impl Browser<'_> {
	/// The browser's Pod and what is known about its screen.
	async fn live(&self) -> Reply<(Target<'_>, V)> {
		let link = load(&self.link)?.ok_or_else(|| failure(Code::BrowserUnavailable))?;
		let target = self.at.target().await?;
		let id = link["operation_id"].as_str().ok_or_else(unavailable)?;
		self.at.session(id, "mcp_session", &target)?;
		Ok((target, link))
	}
	async fn start(&self, request: &BrowserStartRequest) -> Reply<BrowserStarted> {
		if load(&self.link)?.is_some() {
			let (_, link) = self.live().await?;
			return typed(link, Code::BrowserUnavailable);
		}
		let target = self.at.target().await?;
		let id = operation(&request.operation_id)?;
		let port = self.at.scope.config["handover_port"]
			.as_u64()
			.and_then(|port| u16::try_from(port).ok())
			.unwrap_or(6080);
		let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
		self.at
			.start(Session {
				kind: "mcp_session",
				operation: id,
				run: self.run,
				code: format!("exec {} browser session {}", crate::SANDBOX_TOOLS, self.run),
				cwd: None,
				credential: Some(EgressCredential(request.proxy_credential.clone())),
			})
			.await?;
		self.at
			.save_session(&self.link, &json!({"operation_id":id}))
			.await?;
		let settings =
			json!({"token":token,"handover_port":port,"storage_state":request.storage_state});
		let prepared = target.browser(self.run, "prepare", None, settings).await;
		let limit = Duration::from_secs(if prepared.is_ok() { 180 } else { 0 });
		let started = self
			.at
			.await_session(
				(id, "mcp_session"),
				&target,
				limit,
				Code::BrowserStartFailed,
				|| {
					async {
						let status = target.browser(self.run, "status", None, V::Null).await;
						let status = status.ok()?;
						match status["state"].as_str() {
							Some("ready") => Some(Ok(BrowserStarted {
								handover_port: port,
								handover_token: token.clone(),
								display: status["display"].as_str().unwrap_or_default().into(),
							})),
							Some("failed") => Some(Err(failure(Code::BrowserStartFailed))),
							_ => None,
						}
					}
					.boxed()
				},
			)
			.await;
		match started {
			Ok(Ok(started)) => {
				let mut link = json!(started);
				link["operation_id"] = json!(id);
				self.at.save_session(&self.link, &link).await?;
				Ok(started)
			}
			Ok(Err(failed)) => {
				self.end(id).await?;
				Err(failed)
			}
			Err(failed) => {
				// `await_session` stopped it, unless its stop is unconfirmed.
				if *failed.code() == Code::BrowserStartFailed {
					self.forget()?;
				}
				Err(failed)
			}
		}
	}
	async fn call(&self, request: &BrowserCallRequest) -> Reply<BrowserCallResult> {
		let (target, _) = self.live().await?;
		if !request.tool.strip_prefix("browser_").is_some_and(|s| {
			(1..=64).contains(&s.len()) && s.bytes().all(|x| x.is_ascii_lowercase() || x == b'_')
		}) || !request.arguments.is_object()
		{
			return Err(bad());
		}
		let r = target
			.browser(
				self.run,
				"call",
				Some(BROWSER_CALL_SECONDS),
				json!({"tool":request.tool,"arguments":request.arguments}),
			)
			.await?;
		if !r["content"].is_array() || !r["is_error"].is_boolean() {
			return Err(failure(Code::BrowserCallFailed));
		}
		typed(r, Code::BrowserCallFailed)
	}
	async fn state(&self) -> Reply<BrowserState> {
		let (target, _) = self.live().await?;
		let r = target.browser(self.run, "state", None, V::Null).await?;
		if !r["storage_state"].is_object() {
			return Err(failure(Code::BrowserStateFailed));
		}
		typed(r, Code::BrowserStateFailed)
	}
	async fn address(&self) -> Reply<Address> {
		let (target, _) = self.live().await?;
		if target.ip.is_empty() {
			return Err(failure(Code::BrowserUnavailable));
		}
		Ok(Address { address: target.ip })
	}
	/// Stop the browser and hand over what it held, if it still answers.
	async fn stop(&self) -> Reply<BrowserStopped> {
		let Some(link) = load(&self.link)? else {
			return Ok(BrowserStopped {
				storage_state: None,
			});
		};
		let id = link["operation_id"].as_str().ok_or_else(unavailable)?;
		let held = self.state().await.ok().map(|state| state.storage_state);
		self.end(id).await?;
		Ok(BrowserStopped {
			storage_state: held,
		})
	}
	/// The link is what finds the browser again, so it stays until the stop is
	/// proven.
	async fn end(&self, id: &str) -> Reply<()> {
		let deadline = Instant::now() + BROWSER_STOP;
		loop {
			let record = self.at.scope.stop_operation(id, "mcp_session").await?;
			if !crate::execution_pod::active(&record) {
				return self.forget();
			}
			if Instant::now() >= deadline {
				return Err(failure(Code::StopFailed));
			}
			sleep(Duration::from_millis(200)).await;
		}
	}
	fn forget(&self) -> Reply<()> {
		std::fs::remove_file(&self.link).map_err(|_| unavailable())
	}
}

#[async_trait::async_trait]
impl GuestControl for Controller {
	async fn write_file(
		&self,
		task: Uuid,
		call: TaskRequest<FileWriteRequest>,
	) -> Reply<FileWriteResult> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		at.agent_files("write", &request).await
	}
	async fn read_file(&self, task: Uuid, call: TaskRequest<FileReadRequest>) -> Reply<FileChunk> {
		let (at, request) = self.bind(task, call, Gate::Read).await?;
		at.agent_files("read", &request).await
	}
	async fn patch_files(
		&self,
		task: Uuid,
		call: TaskRequest<FilePatchRequest>,
	) -> Reply<FilePatchResult> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		// A patch names the volume its claim was first sent to. Another volume
		// holds no receipt of it, and a wiped one has lost files the receipt
		// answers for, so nothing is applied or replayed there (#2188).
		let target = at.target().await?;
		let mounted = read(&at.scope.space_file(&target.pod)).map_err(|_| unavailable())?;
		let uid = &request.claim_uid;
		if mounted["claim_uid"] != json!(uid)
			|| !at
				.scope
				.same_volume(&target.pod, uid, request.clears)
				.await?
		{
			return Err(failure(Code::LayerGone));
		}
		// The check above answers early. A wipe that lands after it is refused by the
		// helper under its receipt lock, so no lock of the Runner spans the call, and the
		// call goes to the Pod that was checked (#2199).
		{
			let _lock = at.scope.journal_lock.lock().await;
			at.scope.touch(&target.pod, &target.uid)?;
		}
		at.files_in(&target, "patch", &request).await
	}
	async fn search_files(
		&self,
		task: Uuid,
		call: TaskRequest<FileSearchRequest>,
	) -> Reply<FileSearchResult> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		at.agent_files("search", &request).await
	}
	async fn list_files(
		&self,
		task: Uuid,
		call: TaskRequest<FileManifestRequest>,
	) -> Reply<FileManifestResult> {
		let (at, request) = self.bind(task, call, Gate::Read).await?;
		at.files("manifest", &request).await
	}
	async fn layer_usage(&self, task: Uuid, call: TaskRequest<SpaceRequest>) -> Reply<Usage> {
		self.used_storage(task, call).await
	}
	async fn thread_status(
		&self,
		task: Uuid,
		call: TaskRequest<ClearStatus>,
	) -> Reply<ThreadWipeProbe> {
		self.probe_thread(task, call).await
	}
	async fn clear_thread(&self, task: Uuid, call: TaskRequest<ClearThread>) -> Reply<Cleared> {
		self.wipe_thread(task, call).await
	}
	async fn start_python(
		&self,
		task: Uuid,
		call: TaskRequest<PythonStartRequest>,
	) -> Reply<PythonSession> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		let lock = at.run_lock(&request.run_id)?;
		let _serial = lock.lock().await;
		at.python_open(&request.run_id)?;
		let mut session = at
			.python_session(&request.run_id, None, request.proxy_credential)
			.await?;
		session.scratch_space_id = at.space;
		Ok(session)
	}
	async fn run_cell(
		&self,
		task: Uuid,
		call: TaskRequest<CommandRequest>,
	) -> Reply<CommandResult> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		let lock = at.run_lock(&request.run_id)?;
		let _serial = lock.lock().await;
		at.python_cell(request).await
	}
	async fn stop_python(&self, task: Uuid, call: TaskRequest<RunRequest>) -> Reply<Stopped> {
		self.stop_sessions(task, call, "python_session").await
	}
	async fn start_mcp(&self, task: Uuid, call: TaskRequest<McpStartRequest>) -> Reply<McpSession> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		let lock = self.session_lock(operation(&request.operation_id)?.into())?;
		let _serial = lock.lock().await;
		at.start_mcp(request).await
	}
	async fn call_mcp(&self, task: Uuid, call: TaskRequest<McpCallRequest>) -> Reply<McpReply> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		let id = operation(&request.operation_id)?;
		let lock = self.session_lock(id.into())?;
		let _serial = lock.try_lock().map_err(|_| failure(Code::McpBusy))?;
		let target = at.target().await?;
		at.session(id, "mcp_session", &target)?;
		let limit = seconds(request.timeout_seconds, 3600)?;
		if !request.message.is_object() {
			return Err(bad());
		}
		let socket = format!("/run/aidash/mcp-{id}.sock");
		let args = [HELPER, "mcp", "call", &socket, &limit.to_string()];
		let r = target
			.client(&args, request.message.clone(), limit + 10)
			.await
			.map_err(|_| failure(Code::McpCallFailed))?;
		if !r["message"].is_object() {
			return Err(failure(Code::McpCallFailed));
		}
		Ok(McpReply {
			ready: r["ready"] == true,
			result: McpCallResult {
				message: r["message"].clone(),
			},
		})
	}
	async fn stop_mcp(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<CommandResult> {
		let (at, request) = self.bind(task, call, Gate::Placement).await?;
		let id = operation(&request.operation_id)?;
		let lock = self.session_lock(id.into())?;
		let _serial = lock.lock().await;
		at.reply(&at.scope.stop_operation(id, "mcp_session").await?)
	}
	async fn stop_run_mcp(&self, task: Uuid, call: TaskRequest<RunRequest>) -> Reply<Stopped> {
		self.stop_sessions(task, call, "mcp_session").await
	}
	async fn start_browser(
		&self,
		task: Uuid,
		call: TaskRequest<BrowserStartRequest>,
	) -> Reply<BrowserStarted> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		let lock = at.run_lock(&request.run_id)?;
		let _serial = lock.lock().await;
		at.browser(&request.run_id)?.start(&request).await
	}
	async fn call_browser(
		&self,
		task: Uuid,
		call: TaskRequest<BrowserCallRequest>,
	) -> Reply<BrowserCallResult> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		let lock = at.run_lock(&request.run_id)?;
		let _serial = lock.try_lock().map_err(|_| failure(Code::BrowserBusy))?;
		at.browser(&request.run_id)?.call(&request).await
	}
	async fn browser_state(
		&self,
		task: Uuid,
		call: TaskRequest<BrowserRequest>,
	) -> Reply<BrowserState> {
		let (at, request) = self.bind(task, call, Gate::Placement).await?;
		let lock = at.run_lock(&request.run_id)?;
		let _serial = lock.lock().await;
		at.browser(&request.run_id)?.state().await
	}
	async fn browser_address(&self, task: Uuid, call: TaskRequest<RunRequest>) -> Reply<Address> {
		let (at, request) = self.bind(task, call, Gate::Placement).await?;
		let lock = at.run_lock(&request.run_id)?;
		let _serial = lock.lock().await;
		at.browser(&request.run_id)?.address().await
	}
	async fn stop_browser(
		&self,
		task: Uuid,
		call: TaskRequest<BrowserRequest>,
	) -> Reply<BrowserStopped> {
		let (at, request) = self.bind(task, call, Gate::Placement).await?;
		let lock = at.run_lock(&request.run_id)?;
		let _serial = lock.lock().await;
		at.browser(&request.run_id)?.stop().await
	}
	async fn start_preview(
		&self,
		task: Uuid,
		call: TaskRequest<PreviewStartRequest>,
	) -> Reply<PreviewTarget> {
		let (at, request) = self.bind(task, call, Gate::Admission).await?;
		let lock = self.session_lock(at.allocation.clone())?;
		let _serial = lock.lock().await;
		at.start_preview(request).await
	}
	async fn stop_preview(
		&self,
		task: Uuid,
		call: TaskRequest<OperationRequest>,
	) -> Reply<CommandResult> {
		// Use Gate::Journal so a preview stopped by completed suspension or a
		// replaced generation returns its settled journal proof without letting
		// expired leases or in-flight suspend_pending confirm termination (M2-2).
		let (at, request) = self.bind(task, call, Gate::Journal).await?;
		let lock = self.session_lock(at.allocation.clone())?;
		let _serial = lock.lock().await;
		at.stop_preview(&request.operation_id).await
	}
}
impl Controller {
	/// Stop the sessions of one kind that a Run holds.
	async fn stop_sessions(
		&self,
		task: Uuid,
		call: TaskRequest<RunRequest>,
		kind: &str,
	) -> Reply<Stopped> {
		let (at, request) = self.bind(task, call, Gate::Placement).await?;
		let lock = at.run_lock(&request.run_id)?;
		let _serial = lock.lock().await;
		at.scope
			.stop_matching(&request.run_id, "stopped", |r| r["kind"] == kind)
			.await
	}
}
