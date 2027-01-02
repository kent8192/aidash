//! Drive a supervised ACP process inside a caller-provisioned, isolated job.
//! The caller provisions the mounts, network rules, and process containment.

use std::{
	collections::HashSet,
	ffi::OsString,
	io,
	path::{Path, PathBuf},
	process::Stdio,
	sync::{Arc, Mutex},
	time::Duration,
};

use aidash_runner_protocol::job::{
	AcpTurnUsage, DELEGATED_EXEC_SOCKET_PATH, DELEGATED_EXEC_TOKEN_PATH, OAuthRefreshGrant,
};
use serde::{Deserialize, Serialize};
use tokio::{process::Command, time::Instant};

use crate::{
	AuthenticationMethod, CancellationToken, ExternalAgentRecord, McpServer, Observation, Outcome,
	PermissionBroker, Provisions, Recorder, Request, SkippedServer, StopReason, TurnError,
	TurnEvent, UpdateSource,
	capture::CapturedHistory,
	delegated::DEFAULT_FORWARD_BIN_DIR,
	exchange_with,
	usage::{TranscriptSnapshot, add_usage},
};
pub use crate::{GatewayConfig, harness::Harness};
use agent_client_protocol::v1::schema::ToolCallId;

/// Where the image keeps the programs an adapter and a Plugin may start.
pub(crate) const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// The longest closing message kept for [`Report::final_text`].
const MAX_FINAL_TEXT: usize = 128 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
	pub harness: Harness,
	/// The supervisor enforces its own independent deadline for the job.
	pub timeout_seconds: u64,
	pub request: JobRequest,
	#[serde(default)]
	pub gateway: Option<GatewayConfig>,
	/// The longest one permission request waits for an answer. The server sets
	/// it from the longest a person has to answer an approval; absent means ten
	/// minutes. The job's own deadline cuts it shorter.
	#[serde(default)]
	pub permission_wait_seconds: Option<u64>,
	/// Run `Harness::Antigravity` in 2-container delegated sandbox mode using
	/// personal-subscription OAuth without a model gateway (ADR 0298).
	#[serde(default)]
	pub delegated_sandbox: bool,
	/// Whether `search_web` is allowed during a delegated sandbox turn (ADR 0298).
	#[serde(default)]
	pub allow_search_web: bool,
}

/// How long a permission request waits when the server names no limit.
pub const DEFAULT_PERMISSION_WAIT: Duration = Duration::from_secs(600);

impl Job {
	pub fn permission_wait(&self) -> Duration {
		self.permission_wait_seconds
			.map_or(DEFAULT_PERMISSION_WAIT, Duration::from_secs)
	}
}

#[derive(Clone, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum JobRequest {
	InspectAuthentication,
	Authenticate,
	Renew,
	Prompt {
		session: Option<String>,
		text: String,
		model: Option<String>,
	},
	RecoverHistory {
		session: String,
	},
}

impl JobRequest {
	fn into_request(self) -> Request {
		match self {
			Self::InspectAuthentication => Request::InspectAuthentication,
			Self::Authenticate | Self::Renew => unreachable!("login is a separate CLI operation"),
			JobRequest::Prompt {
				session,
				text,
				model,
			} => Request::Prompt {
				session: session.map(Into::into),
				text,
				model: model.map(Into::into),
			},
			Self::RecoverHistory { session } => Request::RecoverHistory {
				session: session.into(),
			},
		}
	}
}

/// What became of a job.
#[derive(Serialize)]
pub struct Report {
	#[serde(flatten)]
	pub outcome: JobOutcome,
	pub session: Option<String>,
	pub agent_name: Option<String>,
	pub agent_version: Option<String>,
	pub model: Option<String>,
	pub prompt_queued: bool,
	pub authentication_methods: Vec<AuthenticationMethod>,
	/// What the agent said after its last tool call, cut at 128 KiB.
	pub final_text: Option<String>,
	/// Token and prompt-cache usage accumulated during this turn (ADR 0298).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub usage: Option<AcpTurnUsage>,
}

/// A report with the records of the exchange.
#[derive(Serialize)]
pub struct Reply {
	#[serde(flatten)]
	pub report: Report,
	pub records: Vec<ExternalAgentRecord>,
	pub history_truncated: bool,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JobOutcome {
	Stopped {
		reason: StopReason,
	},
	HistoryReplayed,
	AuthenticationInspected,
	Authenticated,
	Failed {
		reason: String,
		#[serde(skip_serializing_if = "Option::is_none")]
		resets_at_unix: Option<i64>,
		#[serde(skip_serializing_if = "Option::is_none")]
		retry_after_secs: Option<u64>,
	},
}

impl Report {
	pub fn failed(reason: &str) -> Self {
		Progress::default().report(JobOutcome::Failed {
			reason: reason.into(),
			resets_at_unix: None,
			retry_after_secs: None,
		})
	}
}

impl From<Result<Outcome, TurnError>> for JobOutcome {
	fn from(result: Result<Outcome, TurnError>) -> Self {
		match result {
			Ok(Outcome::Prompt(reason)) => Self::Stopped { reason },
			Ok(Outcome::HistoryReplayed) => Self::HistoryReplayed,
			Ok(Outcome::AuthenticationInspected) => Self::AuthenticationInspected,
			Ok(Outcome::Authenticated) => Self::Authenticated,
			Err(error) => {
				let (resets_at_unix, retry_after_secs) = match &error {
					TurnError::AllowanceExhausted { resets_at_unix } => (*resets_at_unix, None),
					TurnError::RateLimited { retry_after_secs } => (None, *retry_after_secs),
					TurnError::AdapterReason {
						resets_at_unix,
						retry_after_secs,
						..
					} => (*resets_at_unix, *retry_after_secs),
					_ => (None, None),
				};
				Self::Failed {
					reason: error.reason().to_owned(),
					resets_at_unix,
					retry_after_secs,
				}
			}
		}
	}
}

#[derive(Default)]
struct Progress {
	session: Option<String>,
	agent_name: Option<String>,
	agent_version: Option<String>,
	model: Option<String>,
	prompt_queued: bool,
	authentication_methods: Vec<AuthenticationMethod>,
	tool_calls: HashSet<ToolCallId>,
	final_text: String,
	acp_usage: Option<AcpTurnUsage>,
}

impl Progress {
	fn observe(&mut self, event: TurnEvent) {
		match event {
			TurnEvent::AuthenticationMethods(methods) => self.authentication_methods = methods,
			TurnEvent::Initialized { name, version } => {
				self.agent_name = name;
				self.agent_version = version;
			}
			TurnEvent::SessionStarted(session) | TurnEvent::SessionRestored(session) => {
				self.session = Some(session.0.to_string());
			}
			TurnEvent::ModelReported(model) => self.model = Some(model.0.to_string()),
			TurnEvent::PromptQueued => self.prompt_queued = true,
			TurnEvent::Usage(delta) => add_usage(&mut self.acp_usage, delta),
			TurnEvent::Update {
				source: UpdateSource::Live,
				update,
			} => self.follow(update),
			_ => {}
		}
	}

	/// Keep what the agent says until it starts another tool call.
	fn follow(&mut self, update: Observation) {
		match update {
			Observation::Message(text) => {
				let room = MAX_FINAL_TEXT.saturating_sub(self.final_text.len());
				self.final_text
					.push_str(&text[..text.floor_char_boundary(room)]);
			}
			Observation::Tool { id, .. } => {
				if self.tool_calls.insert(id) {
					self.final_text.clear();
				}
			}
			_ => {}
		}
	}

	fn report(&mut self, outcome: JobOutcome) -> Report {
		self.report_with_usage(outcome, None)
	}

	fn report_with_usage(&mut self, outcome: JobOutcome, usage: Option<AcpTurnUsage>) -> Report {
		let progress = std::mem::take(self);
		Report {
			outcome,
			session: progress.session,
			agent_name: progress.agent_name,
			agent_version: progress.agent_version,
			model: progress.model,
			prompt_queued: progress.prompt_queued,
			authentication_methods: progress.authentication_methods,
			final_text: Some(progress.final_text).filter(|text| !text.is_empty()),
			usage: usage.or(progress.acp_usage),
		}
	}
}

/// The supervisor provisions a fresh HOME and the live workspace for a turn.
/// A separate sign-in Pod supplies the browser challenge file.
#[derive(Clone, Copy)]
pub struct Mounts<'a> {
	pub adapters: &'a Path,
	pub profile: &'a Path,
	pub work: &'a Path,
	/// Optional job-scoped directory for XDG state and cache. May be disjoint
	/// from `work` or a dedicated subdirectory inside `work`.
	pub session: Option<&'a Path>,
	pub authentication_challenge_file: Option<&'a Path>,
	/// The address of the CONNECT proxy, with any credential it takes. It comes from the
	/// supervisor and never from the model request.
	pub proxy: Option<&'a str>,
}

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
	#[error("invalid ACP job deadline")]
	InvalidDeadline,
	#[error("ACP mounts must be three separate absolute directories")]
	InvalidMounts,
	#[error("invalid ACP gateway configuration")]
	InvalidGateway,
	#[error("could not launch the configured ACP adapter")]
	Launch(#[source] io::Error),
}

/// What the host adds to a job.
#[derive(Default)]
pub struct Host {
	/// Consumed only by the login CLI in a renewal Pod.
	pub refresh: Option<OAuthRefreshGrant>,
	/// Set when an Antigravity renewal Pod staged a `LocalAuthBundleGrant` into `HOME`
	/// before spawning `agy` (ADR 0298).
	pub auth_bundle_generation: Option<i64>,
	/// Context directory passed to `AIDASH_ACP_CONTEXT_DIR` in delegated sandbox turns.
	pub context_dir: Option<PathBuf>,
	/// Operation ID passed to `AIDASH_ACP_OPERATION_ID` in delegated sandbox turns.
	pub operation_id: Option<String>,
	/// Answers permission requests. Without a broker every one is rejected.
	pub permissions: Option<Arc<dyn PermissionBroker>>,
	pub mcp_servers: Vec<McpServer>,
	/// Servers the host left out. The turn records each one.
	pub skipped_servers: Vec<SkippedServer>,
	/// Numbers the records. A clone lets the host add its own.
	pub records: Recorder,
}

/// Launch the chosen adapter with the mounted profile and no inherited
/// credentials. The supervisor owns the complete process tree.
pub async fn run(
	mounts: Mounts<'_>,
	job: Job,
	cancel: CancellationToken,
) -> Result<Reply, ProcessError> {
	run_observed(mounts, job, cancel, |_| {}).await
}

/// Emit each bounded Task record as it is captured. Authentication produces no records.
pub async fn run_observed(
	mounts: Mounts<'_>,
	job: Job,
	cancel: CancellationToken,
	accepted: impl Fn(&ExternalAgentRecord) + Send + Sync + 'static,
) -> Result<Reply, ProcessError> {
	run_with_permissions(mounts, job, cancel, accepted, None).await
}

/// As [`run_observed`], asking `permissions` about each permission request.
/// Without one, every request is rejected.
pub async fn run_with_permissions(
	mounts: Mounts<'_>,
	job: Job,
	cancel: CancellationToken,
	accepted: impl Fn(&ExternalAgentRecord) + Send + Sync + 'static,
	permissions: Option<Arc<dyn PermissionBroker>>,
) -> Result<Reply, ProcessError> {
	let recovering_history = matches!(job.request, JobRequest::RecoverHistory { .. });
	let history = Arc::new(CapturedHistory::default());
	let captured = Arc::clone(&history);
	let host = Host {
		permissions,
		..Host::default()
	};
	let report = run_streaming(mounts, job, cancel, host, move |record| {
		captured.capture(record, &accepted);
	})
	.await?;
	let (records, too_large) = history.take();
	let cut_short = recovering_history
		&& matches!(report.outcome, JobOutcome::Failed { .. })
		&& !records.is_empty();
	Ok(Reply {
		report,
		records,
		history_truncated: too_large || cut_short,
	})
}

/// Run the job and hand on every record as it happens, keeping none.
pub async fn run_streaming(
	mounts: Mounts<'_>,
	job: Job,
	cancel: CancellationToken,
	host: Host,
	stream: impl Fn(ExternalAgentRecord) + Send + Sync + 'static,
) -> Result<Report, ProcessError> {
	if !matches!(job.timeout_seconds, 1..=3_600) {
		return Err(ProcessError::InvalidDeadline);
	}
	let turn = matches!(
		job.request,
		JobRequest::Prompt { .. } | JobRequest::RecoverHistory { .. }
	);
	let delegated_sandbox = job.delegated_sandbox
		|| std::env::var_os("AIDASH_ACP_DELEGATED_SANDBOX").is_some_and(|v| v == "1");
	let delegated_antigravity = delegated_sandbox && job.harness == Harness::Antigravity;
	let guest = std::env::var_os("AIDASH_ACP_GUEST_EXEC").is_some();
	if (turn && job.gateway.is_none() && !delegated_antigravity)
		|| (delegated_sandbox && turn && job.harness != Harness::Antigravity)
		|| (guest && !turn)
	{
		return Err(ProcessError::InvalidGateway);
	}
	let gateway_host = job
		.gateway
		.as_ref()
		.map(|gateway| gateway.validate().map_err(|_| ProcessError::InvalidGateway))
		.transpose()?;
	let (adapters, profile, work, session) = directories(mounts)?;
	let session_dir = if matches!(
		job.request,
		JobRequest::Prompt { .. } | JobRequest::RecoverHistory { .. }
	) {
		session
	} else {
		None
	};
	if let Some(ref session_dir) = session_dir {
		std::fs::create_dir_all(session_dir.join("state")).map_err(ProcessError::Launch)?;
		std::fs::create_dir_all(session_dir.join("cache")).map_err(ProcessError::Launch)?;
	}
	let mut progress = Progress::default();
	if let JobRequest::RecoverHistory { session } = &job.request {
		progress.session = Some(session.clone());
	}
	let progress = Arc::new(Mutex::new(progress));
	let timeout = Duration::from_secs(job.timeout_seconds);
	let deadline = Instant::now() + timeout;
	let login = matches!(job.request, JobRequest::Authenticate | JobRequest::Renew);
	let is_renew = matches!(job.request, JobRequest::Renew);
	let mut transcript_usage: Option<AcpTurnUsage> = None;
	let result = if cancel.is_cancelled() {
		Err(TurnError::CancelledBeforePrompt)
	} else if login
		&& (job.gateway.is_some()
			|| !matches!(job.harness, Harness::ClaudeCode | Harness::Antigravity)
			|| (job.harness == Harness::ClaudeCode && is_renew != host.refresh.is_some())
			|| (job.harness == Harness::Antigravity
				&& is_renew != host.auth_bundle_generation.is_some()))
	{
		Err(TurnError::AuthenticationUnavailable)
	} else if login && job.harness == Harness::ClaudeCode {
		claude_account_login(
			mounts,
			host.refresh,
			deadline.saturating_duration_since(Instant::now()),
			&cancel,
		)
		.await?
	} else if login && job.harness == Harness::Antigravity {
		antigravity_account_auth(
			mounts,
			is_renew,
			deadline.saturating_duration_since(Instant::now()),
			&cancel,
		)
		.await?
	} else {
		let transcript_snapshot = (turn && job.harness == Harness::Antigravity)
			.then(|| TranscriptSnapshot::capture(&profile));
		let (program, args) = job
			.harness
			.command_for(job.gateway.is_some(), delegated_antigravity);
		let asks = host.permissions.is_some();
		let mut environment: Vec<(&'static str, String)> = asks
			.then(|| job.harness.asking_environment())
			.flatten()
			.into_iter()
			.chain(
				job.gateway
					.iter()
					.flat_map(|gateway| job.harness.gateway_environment(gateway)),
			)
			.collect();
		let forward_bin = delegated_antigravity.then(|| {
			std::env::var("AIDASH_ACP_FORWARD_BIN")
				.ok()
				.filter(|v| !v.is_empty())
				.unwrap_or_else(|| DEFAULT_FORWARD_BIN_DIR.to_owned())
		});
		if let Some(ref forward_bin) = forward_bin {
			let exec_socket = std::env::var("AIDASH_ACP_EXEC_SOCKET")
				.ok()
				.filter(|v| !v.is_empty())
				.unwrap_or_else(|| DELEGATED_EXEC_SOCKET_PATH.to_owned());
			let exec_token_file = std::env::var("AIDASH_ACP_EXEC_TOKEN_FILE")
				.ok()
				.filter(|v| !v.is_empty())
				.unwrap_or_else(|| DELEGATED_EXEC_TOKEN_PATH.to_owned());
			let context_dir = host
				.context_dir
				.as_ref()
				.map(|p| p.to_string_lossy().into_owned())
				.or_else(|| std::env::var("AIDASH_ACP_CONTEXT_DIR").ok())
				.unwrap_or_else(|| "/context".to_owned());
			environment.push(("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1".to_owned()));
			environment.push(("AGY_CLI_DISABLE_AUTO_UPDATE", "1".to_owned()));
			environment.push(("SHELL", format!("{forward_bin}/bash")));
			environment.push(("AIDASH_ACP_EXEC_SOCKET", exec_socket));
			environment.push(("AIDASH_ACP_EXEC_TOKEN_FILE", exec_token_file));
			environment.push((
				"AIDASH_ACP_ALLOW_SEARCH_WEB",
				if job.allow_search_web { "1" } else { "0" }.to_owned(),
			));
			environment.push(("AIDASH_ACP_WORK_DIR", work.to_string_lossy().into_owned()));
			environment.push(("AIDASH_ACP_CONTEXT_DIR", context_dir));
			if let Some(operation_id) = host
				.operation_id
				.or_else(|| std::env::var("AIDASH_ACP_OPERATION_ID").ok())
				.filter(|v| !v.trim().is_empty())
			{
				environment.push(("AIDASH_ACP_OPERATION_ID", operation_id));
			}
		}
		let mut child = command(
			&adapters,
			&profile,
			&work,
			session_dir.as_deref(),
			program,
			None,
			mounts.proxy,
			gateway_host.as_deref(),
			forward_bin.as_deref(),
		)
		.args(args)
		.envs(environment)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.kill_on_drop(true)
		.spawn()
		.map_err(ProcessError::Launch)?;
		let stdin = child.stdin.take().expect("piped adapter stdin");
		let stdout = child.stdout.take().expect("piped adapter stdout");
		let observed = Arc::clone(&progress);
		let provisions = Provisions {
			cwd: if guest { "/work".into() } else { work },
			gateway: job.gateway,
			mode: asks.then(|| job.harness.asking_mode()),
			permissions: host.permissions,
			mcp_servers: host.mcp_servers,
			skipped_servers: host.skipped_servers,
			records: host.records,
		};
		let result = exchange_with(
			stdin,
			stdout,
			job.request.into_request(),
			provisions,
			deadline.saturating_duration_since(Instant::now()),
			cancel,
			move |event| match event {
				TurnEvent::ExternalAgent(record) => stream(record),
				event => observed.lock().expect("ACP job progress").observe(event),
			},
		)
		.await;
		// Reap the adapter even if it keeps serving the connection after a turn.
		// The provisioned job contains any descendants until its own teardown.
		let _ = child.start_kill();
		let _ = child.wait().await;
		if let Some(snapshot) = transcript_snapshot {
			transcript_usage = snapshot.collect_delta();
		}
		result
	};
	let mut progress = progress.lock().expect("ACP job progress");
	Ok(progress.report_with_usage(result.into(), transcript_usage))
}

/// The only process allowed to receive a refresh token is the renewal CLI.
async fn claude_account_login(
	mounts: Mounts<'_>,
	refresh: Option<OAuthRefreshGrant>,
	timeout: Duration,
	cancel: &CancellationToken,
) -> Result<Result<Outcome, TurnError>, ProcessError> {
	let challenge = if refresh.is_none() {
		let Some(file) = mounts.authentication_challenge_file else {
			return Ok(Err(TurnError::InteractiveAuthenticationRequired));
		};
		Some((file, Harness::ClaudeCode))
	} else {
		None
	};
	let (program, _) = Harness::ClaudeCode.command(false);
	let mut login = command(
		mounts.adapters,
		mounts.profile,
		mounts.work,
		None,
		program,
		challenge,
		mounts.proxy,
		None,
		None,
	);
	if let Some(grant) = refresh {
		login
			.env("CLAUDE_CODE_OAUTH_REFRESH_TOKEN", grant.refresh_token)
			.env("CLAUDE_CODE_OAUTH_SCOPES", grant.scopes.join(" "));
	}
	let mut child = login
		.args(["--cli", "auth", "login", "--claudeai"])
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.kill_on_drop(true)
		.spawn()
		.map_err(ProcessError::Launch)?;
	wait_auth_child(&mut child, timeout, cancel).await
}

/// Run `agy acp --login` (interactive sign-in) or `agy login --status` (out-of-band
/// token refresh using `agy`'s built-in Google OAuth2 refresh flow) against
/// `$HOME/.gemini/antigravity-cli/antigravity-oauth-token` (ADR 0298).
async fn antigravity_account_auth(
	mounts: Mounts<'_>,
	is_renew: bool,
	timeout: Duration,
	cancel: &CancellationToken,
) -> Result<Result<Outcome, TurnError>, ProcessError> {
	let challenge = if !is_renew {
		let Some(file) = mounts.authentication_challenge_file else {
			return Ok(Err(TurnError::InteractiveAuthenticationRequired));
		};
		Some((file, Harness::Antigravity))
	} else {
		None
	};
	let (program, _) = Harness::Antigravity.command(false);
	let mut login = command(
		mounts.adapters,
		mounts.profile,
		mounts.work,
		None,
		program,
		challenge,
		mounts.proxy,
		None,
		None,
	);
	login
		.env("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")
		.env("AGY_CLI_DISABLE_AUTO_UPDATE", "1");
	if is_renew {
		login.args(["login", "--status"]);
	} else {
		login.args(["acp", "--login"]);
	}
	let mut child = login
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null())
		.kill_on_drop(true)
		.spawn()
		.map_err(ProcessError::Launch)?;
	wait_auth_child(&mut child, timeout, cancel).await
}

async fn wait_auth_child(
	child: &mut tokio::process::Child,
	timeout: Duration,
	cancel: &CancellationToken,
) -> Result<Result<Outcome, TurnError>, ProcessError> {
	let outcome = tokio::select! {
		status = tokio::time::timeout(timeout, child.wait()) => match status {
			Ok(Ok(status)) if status.success() => Ok(Outcome::Authenticated),
			Ok(Ok(_)) => Err(TurnError::AuthenticationRequired),
			Ok(Err(_)) => Err(TurnError::Disconnected),
			Err(_) => Err(TurnError::TimedOut),
		},
		_ = cancel.cancelled() => Err(TurnError::CancelledBeforePrompt),
	};
	if outcome.is_err() {
		let _ = child.start_kill();
		let _ = child.wait().await;
	}
	Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn command(
	adapters: &Path,
	profile: &Path,
	work: &Path,
	session: Option<&Path>,
	program: &str,
	auth: Option<(&Path, Harness)>,
	proxy: Option<&str>,
	gateway_host: Option<&str>,
	forward_bin: Option<&str>,
) -> Command {
	let helper = std::env::var_os("AIDASH_ACP_GUEST_EXEC");
	let mut command = if let Some(helper) = &helper {
		let mut cmd = Command::new(helper);
		cmd.args([
			"guest-exec",
			"normal",
			"/scratch-system/image-root/rootfs",
			".",
		])
		.arg(Path::new("/.aidash-acp/opt/aidash/adapters/node_modules/.bin").join(program));
		cmd
	} else {
		Command::new(adapters.join(program))
	};
	let (profile, session) = if helper.is_some() {
		(
			Path::new("/var/lib/aidash-acp/home"),
			Some(Path::new("/var/lib/aidash-acp/session")),
		)
	} else {
		(profile, session)
	};
	command.env_clear().env("HOME", profile).current_dir(work);
	if let Some(session) = session {
		command
			.env("XDG_STATE_HOME", session.join("state"))
			.env("XDG_CACHE_HOME", session.join("cache"));
	}
	let no_proxy = match gateway_host {
		Some(host)
			if !host.eq_ignore_ascii_case("localhost") && host != "127.0.0.1" && host != "::1" =>
		{
			format!("localhost,127.0.0.1,::1,{host}")
		}
		_ => "localhost,127.0.0.1,::1".to_owned(),
	};
	if let Some(proxy) = proxy {
		command
			.env("HTTPS_PROXY", proxy)
			.env("HTTP_PROXY", proxy)
			.env("NO_PROXY", &no_proxy)
			.env("NODE_USE_ENV_PROXY", "1");
	} else if gateway_host.is_some() {
		command.env("NO_PROXY", &no_proxy);
	}
	let mut path = OsString::new();
	if let Some((challenge_file, harness)) = auth {
		let browser = adapters.join("login");
		path.push(browser.as_os_str());
		path.push(":");
		command
			.env("BROWSER", browser.join("xdg-open"))
			.env("AIDASH_ACP_AUTH_CHALLENGE_FILE", challenge_file)
			.env("AIDASH_ACP_AUTH_HARNESS", harness.as_str());
	}
	if let Some(forward_bin) = forward_bin {
		path.push(forward_bin);
		path.push(":");
	}
	if helper.is_some() {
		path.push("/.aidash-acp/opt/aidash/adapters/node_modules/.bin:/.aidash-acp/usr/local/bin");
	} else {
		path.push(adapters.as_os_str());
	}
	path.push(":");
	path.push(SYSTEM_PATH);
	command.env("PATH", path);
	command
}

fn directories(
	mounts: Mounts<'_>,
) -> Result<(PathBuf, PathBuf, PathBuf, Option<PathBuf>), ProcessError> {
	let dir = |path: &Path| {
		path.is_absolute()
			.then(|| path.canonicalize().ok())
			.flatten()
			.filter(|path| path.is_dir())
			.ok_or(ProcessError::InvalidMounts)
	};
	let adapters = dir(mounts.adapters)?;
	let profile = dir(mounts.profile)?;
	let work = dir(mounts.work)?;
	for (left, right) in [(&adapters, &profile), (&adapters, &work), (&profile, &work)] {
		if left.starts_with(right) || right.starts_with(left) {
			return Err(ProcessError::InvalidMounts);
		}
	}
	let session = mounts.session.map(dir).transpose()?;
	if let Some(ref session) = session {
		for other in [&adapters, &profile] {
			if session.starts_with(other) || other.starts_with(session) {
				return Err(ProcessError::InvalidMounts);
			}
		}
		if work.starts_with(session) {
			return Err(ProcessError::InvalidMounts);
		}
	}
	Ok((adapters, profile, work, session))
}
