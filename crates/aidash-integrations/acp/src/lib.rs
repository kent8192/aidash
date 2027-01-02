//! ACP v1 over caller-owned streams. The caller owns isolation and process lifetime.

use std::{
	collections::HashSet,
	io, iter,
	path::PathBuf,
	sync::{
		Arc, Mutex,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

pub use agent_client_protocol::v1::schema::{
	EnvVariable, HttpHeader, McpServer, McpServerHttp, McpServerSse, McpServerStdio, StopReason,
};
use agent_client_protocol::{
	Agent, Client, ErrorCode, Lines, is_connection_terminated, is_incoming_transport_closed,
	on_receive_notification, on_receive_request,
	schema::ProtocolVersion,
	v1::{
		ConnectionTo,
		schema::{
			AgentCapabilities, AuthCapabilities, AuthMethod, AuthMethodId, AuthenticateRequest,
			CancelNotification, ClientCapabilities, ClientSessionCapabilities,
			CompactionCapabilities, ContentBlock, CreateTerminalRequest, Implementation,
			InitializeRequest, KillTerminalRequest, LoadSessionRequest, NewSessionRequest,
			PermissionOptionKind, PlanCapabilities, PromptRequest, ReleaseTerminalRequest,
			RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
			ResumeSessionRequest, SelectedPermissionOutcome, SessionConfigId, SessionConfigKind,
			SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelect,
			SessionConfigSelectOptions, SessionConfigValueId, SessionId, SessionNotification,
			SessionUpdate, SetSessionConfigOptionRequest, SubagentCapabilities,
			TerminalOutputRequest, TextContent, ToolCallId, ToolCallStatus,
			WaitForTerminalExitRequest,
		},
	},
};
use futures_util::{SinkExt, TryStreamExt};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec};
pub use tokio_util::sync::CancellationToken;

const MAX_INCOMING_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// How long a cancelled agent may take to end its turn.
const CANCEL_GRACE: Duration = Duration::from_secs(10);
/// How often an agent is told to go on after its harness ended the turn at a
/// rejection. Each time costs a request to the model.
const MAX_ADVICE: usize = 10;

#[cfg(feature = "process")]
pub mod antigravity_auth;
#[cfg(feature = "process")]
pub mod beneath;
#[cfg(any(feature = "history", feature = "process"))]
mod capture;
#[cfg(feature = "process")]
pub mod coordination;
#[cfg(feature = "process")]
pub mod delegated;
mod gateway;
#[cfg(feature = "process")]
mod harness;
#[cfg(feature = "history")]
pub mod history;
mod permissions;
#[cfg(feature = "process")]
pub mod process;
mod records;
#[cfg(feature = "process")]
pub mod shared_context;
#[cfg(feature = "process")]
pub mod stdio_permissions;
#[cfg(feature = "process")]
pub mod usage;
pub use gateway::{GatewayConfig, TOKEN_HEADER};
use permissions::ToolCalls;
pub use permissions::{
	PermissionBroker, PermissionDecision, PermissionQuery, SandboxMounts, SandboxPermissionBroker,
};
pub use records::{ExternalAgentRecord, RecordSource, Recorder};
use records::{payload_without_meta, update_payload};

/// Text carried by these events belongs in an access-controlled Task record.
pub enum TurnEvent {
	ExternalAgent(ExternalAgentRecord),
	AuthenticationMethods(Vec<AuthenticationMethod>),
	Initialized {
		name: Option<String>,
		version: Option<String>,
	},
	SessionStarted(SessionId),
	SessionRestored(SessionId),
	ModelReported(SessionConfigValueId),
	PromptQueued,
	CancellationRequested,
	Usage(aidash_runner_protocol::job::AcpTurnUsage),
	Update {
		source: UpdateSource,
		update: Observation,
	},
}

struct Observations<F> {
	children: Mutex<HashSet<SessionId>>,
	replay: AtomicBool,
	records: Recorder,
	tool_calls: ToolCalls,
	/// Whether the agent has said nothing since its last rejected tool call.
	at_rejection: AtomicBool,
	observe: F,
}

impl<F: Fn(TurnEvent)> Observations<F> {
	fn is_root(&self, session: &SessionId) -> bool {
		self.records.session() == Some(session)
	}

	/// Whether `session` is the root session or a subagent's session it announced.
	fn owns(&self, session: &SessionId) -> bool {
		self.is_root(session)
			|| self
				.children
				.lock()
				.expect("ACP session observations")
				.contains(session)
	}

	fn record(
		&self,
		session: &SessionId,
		source: RecordSource,
		method: &'static str,
		payload: serde_json::Value,
	) {
		let record = self.records.next(session, source, method, payload);
		(self.observe)(TurnEvent::ExternalAgent(record));
	}
}

macro_rules! record_terminal {
	($builder:ident, $observations:ident, $kind:ty, $method:literal, |$request:ident| $data:expr) => {{
		let observations = Arc::clone(&$observations);
		$builder.on_receive_request(
			async move |$request: $kind, responder, _| {
				if !observations.is_root(&$request.session_id) {
					return responder.respond_with_error(agent_client_protocol::Error::invalid_params());
				}
				responder.respond_with_error(agent_client_protocol::Error::method_not_found())?;
				observations.record(
					&$request.session_id,
					RecordSource::Live,
					$method,
					json!({"request": $data, "errorCode": ErrorCode::METHOD_NOT_FOUND}),
				);
				Ok(())
			},
			on_receive_request!(),
		)
	}};
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateSource {
	Live,
	Replayed,
}

pub enum Observation {
	RequestText(String),
	Message(String),
	Tool {
		id: ToolCallId,
		name: Option<String>,
		status: Option<ToolCallStatus>,
	},
	ContextUsage {
		used: u64,
		size: u64,
	},
}

/// Authentication identifiers and transport, with agent-provided commands and
/// credentials omitted from diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AuthenticationMethod {
	pub id: String,
	pub flow: AuthenticationFlow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthenticationFlow {
	Agent,
	Terminal,
}

pub enum Request {
	/// Report the methods advertised at initialization without opening a session.
	InspectAuthentication,
	/// Begin a user-selected, protocol-driven sign-in without sending a prompt.
	Authenticate { method: AuthMethodId },
	/// Continue a previous session only after reconciling any uncertain prompt.
	Prompt {
		session: Option<SessionId>,
		text: String,
		model: Option<SessionConfigValueId>,
	},
	/// Replay an existing session without sending a prompt.
	RecoverHistory { session: SessionId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
	Prompt(StopReason),
	HistoryReplayed,
	AuthenticationInspected,
	Authenticated,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TurnError {
	#[error("the ACP agent selected unsupported protocol version {0}")]
	UnsupportedVersion(ProtocolVersion),
	#[error("the ACP agent cannot restore this session")]
	RestorationUnsupported,
	#[error("the ACP agent cannot replay this session's history")]
	HistoryUnsupported,
	#[error("the ACP session does not offer the requested model")]
	ModelUnavailable,
	#[error("the ACP agent did not confirm the requested model")]
	ModelUnconfirmed,
	#[error("the ACP agent did not enter the mode in which it asks for permission")]
	PermissionModeUnavailable,
	#[error("the person must sign in to the ACP agent")]
	AuthenticationRequired,
	#[error("the ACP agent reported an exhausted subscription allowance")]
	AllowanceExhausted { resets_at_unix: Option<i64> },
	#[error("the ACP agent reported a temporary rate limit")]
	RateLimited { retry_after_secs: Option<u64> },
	#[error("the ACP agent rejected the configured API key")]
	ApiKeyRejected,
	#[error("the ACP agent failed with adapter reason {reason}")]
	AdapterReason {
		reason: String,
		resets_at_unix: Option<i64>,
		retry_after_secs: Option<u64>,
	},
	#[error("the ACP agent does not advertise the requested sign-in method")]
	AuthenticationUnavailable,
	#[error("the requested sign-in requires an interactive terminal")]
	InteractiveAuthenticationRequired,
	#[error("the ACP operation was cancelled before sending a prompt")]
	CancelledBeforePrompt,
	#[error("the ACP agent disconnected before confirming the outcome")]
	Disconnected,
	#[error("the ACP turn reached its deadline before confirming the outcome")]
	TimedOut,
	#[error("ACP request failed with code {0}")]
	Protocol(ErrorCode),
}

/// Reasons that state a fact only this process or its host can observe. An
/// adapter that sends one of them proves nothing, so it stays a protocol error.
const HOST_REASONS: &[&str] = &[
	"unsupported_protocol",
	"restoration_unsupported",
	"history_unsupported",
	"model_unavailable",
	"model_unconfirmed",
	"permission_mode_unavailable",
	"authentication_unavailable",
	"interactive_authentication_required",
	"cancelled",
	"cancelled_before_prompt",
	"disconnected",
	"timed_out",
	"protocol_error",
	"api_key_required",
];

impl TurnError {
	/// The stable reason recorded in the job reply.
	pub fn reason(&self) -> &str {
		match self {
			Self::UnsupportedVersion(_) => "unsupported_protocol",
			Self::RestorationUnsupported => "restoration_unsupported",
			Self::HistoryUnsupported => "history_unsupported",
			Self::ModelUnavailable => "model_unavailable",
			Self::ModelUnconfirmed => "model_unconfirmed",
			Self::PermissionModeUnavailable => "permission_mode_unavailable",
			Self::AuthenticationRequired => "authentication_required",
			Self::AllowanceExhausted { .. } => "allowance_exhausted",
			Self::RateLimited { .. } => "rate_limited",
			Self::ApiKeyRejected => "api_key_rejected",
			Self::AdapterReason { reason, .. } => reason,
			Self::AuthenticationUnavailable => "authentication_unavailable",
			Self::InteractiveAuthenticationRequired => "interactive_authentication_required",
			Self::CancelledBeforePrompt => "cancelled_before_prompt",
			Self::Disconnected => "disconnected",
			Self::TimedOut => "timed_out",
			Self::Protocol(_) => "protocol_error",
		}
	}
}

fn extract_resets_at_unix(data: &serde_json::Value) -> Option<i64> {
	data["rateLimit"]["resetsAt"]
		.as_i64()
		.or_else(|| data["resetsAtUnix"].as_i64())
		.or_else(|| data["resets_at_unix"].as_i64())
		.filter(|&time| time > 0)
}

fn extract_retry_after_secs(data: &serde_json::Value) -> Option<u64> {
	data["retryAfterSecs"]
		.as_u64()
		.or_else(|| data["retry_after_secs"].as_u64())
		.or_else(|| data["rateLimit"]["retryAfterSecs"].as_u64())
		.filter(|&secs| secs > 0)
}

fn is_valid_adapter_reason(reason: &str) -> bool {
	!reason.is_empty()
		&& !HOST_REASONS.contains(&reason)
		&& reason.len() <= 64
		&& reason
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn classify_error_data(data: &serde_json::Value) -> Option<TurnError> {
	let resets_at_unix = extract_resets_at_unix(data);
	let retry_after_secs = extract_retry_after_secs(data);
	let reason = data["reason"]
		.as_str()
		.filter(|r| is_valid_adapter_reason(r));
	let error_kind = data["errorKind"].as_str();
	let http_status = data["httpStatus"]
		.as_u64()
		.or_else(|| data["status"].as_u64());

	if reason == Some("api_key_rejected") || error_kind == Some("api_key_rejected") {
		return Some(TurnError::ApiKeyRejected);
	}
	if reason == Some("authentication_required") {
		return Some(TurnError::AuthenticationRequired);
	}
	// Codex ACP v1 returns this stable discriminator for the account limit.
	if data["codexErrorInfo"] == "usageLimitExceeded" {
		return Some(TurnError::AllowanceExhausted { resets_at_unix });
	}
	// Claude's ordinary rate-limit errors do not establish subscription exhaustion.
	if data["errorKind"] == "rate_limit" && data["rateLimit"]["status"] == "rejected" {
		return Some(TurnError::AllowanceExhausted { resets_at_unix });
	}
	if reason == Some("allowance_exhausted") {
		return Some(TurnError::AllowanceExhausted { resets_at_unix });
	}
	if reason == Some("rate_limited")
		|| error_kind == Some("rate_limited")
		|| error_kind == Some("rate_limit")
		|| http_status == Some(429)
		// A provider that says when to come back asks for back-off (ADR 0193).
		|| http_status == Some(503) && retry_after_secs.is_some()
	{
		return Some(TurnError::RateLimited { retry_after_secs });
	}
	if let Some(reason) = reason {
		return Some(TurnError::AdapterReason {
			reason: reason.to_owned(),
			resets_at_unix,
			retry_after_secs,
		});
	}
	(http_status == Some(503)).then(|| TurnError::AdapterReason {
		reason: "service_unavailable".into(),
		resets_at_unix,
		retry_after_secs: None,
	})
}

impl From<agent_client_protocol::Error> for TurnError {
	fn from(error: agent_client_protocol::Error) -> Self {
		if is_connection_terminated(&error) || is_incoming_transport_closed(&error) {
			Self::Disconnected
		} else if error.code == ErrorCode::AUTH_REQUIRED {
			if let Some(data) = &error.data
				&& matches!(
					data["reason"]
						.as_str()
						.or_else(|| data["errorKind"].as_str()),
					Some("api_key_rejected")
				) {
				Self::ApiKeyRejected
			} else {
				Self::AuthenticationRequired
			}
		} else if let Some(data) = &error.data
			&& let Some(classified) = classify_error_data(data)
		{
			classified
		} else {
			Self::Protocol(error.code)
		}
	}
}

/// An MCP server the agent does not get, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SkippedServer {
	pub server: String,
	pub reason: &'static str,
}

/// What the host provides for one exchange beyond the request.
#[derive(Default)]
pub struct Provisions {
	/// The agent's working directory.
	pub cwd: PathBuf,
	/// Model access through Aidash's gateway instead of a signed-in account.
	pub gateway: Option<GatewayConfig>,
	/// Answers permission requests. Without a broker every one is rejected.
	pub permissions: Option<Arc<dyn PermissionBroker>>,
	/// The mode in which this harness asks before it acts.
	pub mode: Option<&'static str>,
	/// MCP servers the agent connects to in a new and in a restored session.
	pub mcp_servers: Vec<McpServer>,
	/// Servers the host left out. The turn records each one.
	pub skipped_servers: Vec<SkippedServer>,
	/// Numbers the records. A clone lets the host add its own.
	pub records: Recorder,
}

/// Exchanges one prompt or restores its history over a fresh connection.
/// The caller determines whether the requested work was delivered.
pub async fn exchange(
	agent_stdin: impl AsyncWrite + Send + Unpin + 'static,
	agent_stdout: impl AsyncRead + Send + Unpin + 'static,
	cwd: PathBuf,
	request: Request,
	timeout: Duration,
	cancel: CancellationToken,
	observe: impl Fn(TurnEvent) + Send + Sync + 'static,
) -> Result<Outcome, TurnError> {
	let provisions = Provisions {
		cwd,
		..Provisions::default()
	};
	exchange_with(
		agent_stdin,
		agent_stdout,
		request,
		provisions,
		timeout,
		cancel,
		observe,
	)
	.await
}

/// As [`exchange`], with the host's gateway, permission broker and MCP servers.
pub async fn exchange_with(
	agent_stdin: impl AsyncWrite + Send + Unpin + 'static,
	agent_stdout: impl AsyncRead + Send + Unpin + 'static,
	request: Request,
	provisions: Provisions,
	timeout: Duration,
	cancel: CancellationToken,
	observe: impl Fn(TurnEvent) + Send + Sync + 'static,
) -> Result<Outcome, TurnError> {
	if cancel.is_cancelled() {
		return Err(TurnError::CancelledBeforePrompt);
	}
	let incoming = FramedRead::new(
		agent_stdout,
		LinesCodec::new_with_max_length(MAX_INCOMING_FRAME_BYTES),
	)
	.map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid ACP input frame"));
	let outgoing = SinkExt::<String>::sink_map_err(
		FramedWrite::new(agent_stdin, LinesCodec::new()),
		io::Error::other,
	);
	let observations = Arc::new(Observations {
		children: Mutex::default(),
		replay: AtomicBool::new(false),
		records: provisions.records.clone(),
		tool_calls: ToolCalls::default(),
		at_rejection: AtomicBool::new(false),
		observe,
	});
	let updates = Arc::clone(&observations);
	let permissions_seen = Arc::clone(&observations);
	let broker = provisions.permissions.clone();
	let advice = broker.as_ref().and_then(|broker| broker.advice());
	let mut advice = iter::repeat_n(advice, MAX_ADVICE).flatten();
	// A follow-up prompt may restore its session through `session/load`. The
	// earlier exchanges already hold that history, so only a history-only
	// recovery records what the agent replays; otherwise the replay would use up
	// this exchange's record budget before the prompt runs.
	let records_replay = matches!(request, Request::RecoverHistory { .. });

	let builder = Client
		.v1()
		.on_receive_notification(
			async move |notification: SessionNotification, _| {
				if !updates.owns(&notification.session_id) {
					return Ok(());
				}
				if let SessionUpdate::SubagentUpdate(child) = &notification.update {
					let mut children = updates.children.lock().expect("ACP session observations");
					children.insert(child.session_id.clone());
				}
				let replayed = updates.replay.load(Ordering::Relaxed);
				let source = if replayed {
					UpdateSource::Replayed
				} else {
					UpdateSource::Live
				};
				if (records_replay || !replayed)
					&& let Some(payload) = update_payload(&notification.update, replayed)
				{
					updates.tool_calls.note(&notification.session_id, &payload);
					updates.record(
						&notification.session_id,
						if replayed {
							RecordSource::Replayed
						} else {
							RecordSource::Live
						},
						"session/update",
						payload,
					);
				}
				if updates.is_root(&notification.session_id)
					&& let Some(update) = observation(notification.update, source)
				{
					if matches!(update, Observation::Message(_)) {
						updates.at_rejection.store(false, Ordering::Relaxed);
					}
					(updates.observe)(TurnEvent::Update { source, update });
				}
				Ok(())
			},
			on_receive_notification!(),
		)
		.on_receive_request(
			async move |request: RequestPermissionRequest, responder, _| {
				if !permissions_seen.owns(&request.session_id) {
					return responder
						.respond_with_error(agent_client_protocol::Error::invalid_params());
				}
				let decision = match (&broker, payload_without_meta(&request.tool_call)) {
					(Some(broker), Some(tool_call)) => {
						let calls = &permissions_seen.tool_calls;
						broker
							.decide(calls.query(&request.session_id, &tool_call))
							.await
					}
					_ => PermissionDecision::RejectOnce,
				};
				// Only an allow decision selects an allow-once option. A harness
				// that offers none cannot be given anything broader.
				let allowed = (decision == PermissionDecision::AllowOnce)
					.then(|| {
						request
							.options
							.iter()
							.find(|option| option.kind == PermissionOptionKind::AllowOnce)
					})
					.flatten();
				if allowed.is_none() {
					permissions_seen.at_rejection.store(true, Ordering::Relaxed);
				}
				let outcome = allowed
					.or_else(|| {
						request
							.options
							.iter()
							.find(|option| option.kind == PermissionOptionKind::RejectOnce)
					})
					.map_or(RequestPermissionOutcome::Cancelled, |option| {
						RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
							option.option_id.clone(),
						))
					});
				let response = RequestPermissionResponse::new(outcome);
				let payload = json!({
					"toolCall": payload_without_meta(&request.tool_call),
					"options": request.options.iter().filter_map(payload_without_meta).collect::<Vec<_>>(),
					"response": &response,
				});
				responder.respond(response)?;
				permissions_seen.record(
					&request.session_id,
					RecordSource::Live,
					"session/request_permission",
					payload,
				);
				Ok(())
			},
			on_receive_request!(),
		);
	let builder = record_terminal!(
		builder,
		observations,
		CreateTerminalRequest,
		"terminal/create",
		|request| {
			json!({"command": request.command, "args": request.args, "cwd": request.cwd, "outputByteLimit": request.output_byte_limit})
		}
	);
	let builder = record_terminal!(
		builder,
		observations,
		TerminalOutputRequest,
		"terminal/output",
		|request| { json!({"terminalId": request.terminal_id}) }
	);
	let builder = record_terminal!(
		builder,
		observations,
		WaitForTerminalExitRequest,
		"terminal/wait_for_exit",
		|request| { json!({"terminalId": request.terminal_id}) }
	);
	let builder = record_terminal!(
		builder,
		observations,
		KillTerminalRequest,
		"terminal/kill",
		|request| { json!({"terminalId": request.terminal_id}) }
	);
	let builder = record_terminal!(
		builder,
		observations,
		ReleaseTerminalRequest,
		"terminal/release",
		|request| { json!({"terminalId": request.terminal_id}) }
	);
	let turn = builder.connect_with(Lines::new(outgoing, incoming), async move |connection| {
		let setup = setup(&connection, request, provisions, &observations);
		let prepared = tokio::select! {
			biased;
			_ = cancel.cancelled() => return Ok(Err(TurnError::CancelledBeforePrompt)),
			result = setup => result,
		};
		let (id, mut text) = match prepared {
			Ok(Prepared::Prompt(id, text)) => (id, text),
			Ok(Prepared::Complete(outcome)) => return Ok(Ok(outcome)),
			Err(error) => return Ok(Err(error)),
		};
		if cancel.is_cancelled() {
			return Ok(Err(TurnError::CancelledBeforePrompt));
		}
		loop {
			let ended = prompt(&connection, &id, text, &cancel, &observations).await;
			// Codex and Antigravity end the turn when a tool call is rejected, and
			// wait to hear what to do instead.
			let at_rejection = matches!(ended, Ok(StopReason::Cancelled | StopReason::EndTurn))
				&& !cancel.is_cancelled()
				&& observations.at_rejection.swap(false, Ordering::Relaxed);
			match advice.next().filter(|_| at_rejection) {
				Some(advice) => text = advice,
				None => return Ok(ended.map(Outcome::Prompt)),
			}
		}
	});

	tokio::time::timeout(timeout, turn)
		.await
		.map_err(|_| TurnError::TimedOut)?
		.map_err(TurnError::from)?
}

/// Send one prompt and wait for the agent to end its turn.
async fn prompt<F: Fn(TurnEvent) + Sync>(
	connection: &ConnectionTo<Agent>,
	id: &SessionId,
	text: String,
	cancel: &CancellationToken,
	observations: &Observations<F>,
) -> Result<StopReason, TurnError> {
	let prompt = vec![ContentBlock::Text(TextContent::new(text))];
	let payload = json!({"phase": "queued", "prompt": &prompt});
	let response = connection
		.send_request(PromptRequest::new(id.clone(), prompt))
		.block_task();
	observations.record(id, RecordSource::Client, "session/prompt", payload);
	tokio::pin!(response);
	(observations.observe)(TurnEvent::PromptQueued);
	let response = tokio::select! {
		biased;
		response = &mut response => response,
		_ = cancel.cancelled() => {
			connection.send_notification(CancelNotification::new(id.clone()))?;
			(observations.observe)(TurnEvent::CancellationRequested);
			tokio::time::timeout(CANCEL_GRACE, response)
				.await
				.map_err(|_| TurnError::TimedOut)?
		},
	};
	let answered = |payload| {
		observations.record(id, RecordSource::Live, "session/prompt", payload);
	};
	let response = match response {
		Ok(response) => response,
		Err(error) => {
			let error = TurnError::from(error);
			match &error {
				TurnError::AllowanceExhausted { resets_at_unix } => answered(
					json!({"phase": "response", "error": "allowance_exhausted", "resetsAtUnix": resets_at_unix}),
				),
				TurnError::RateLimited { retry_after_secs } => answered(
					json!({"phase": "response", "error": "rate_limited", "retryAfterSecs": retry_after_secs}),
				),
				TurnError::ApiKeyRejected => {
					answered(json!({"phase": "response", "error": "api_key_rejected"}));
				}
				TurnError::AdapterReason {
					reason,
					resets_at_unix,
					retry_after_secs,
				} => {
					let mut payload = json!({"phase": "response", "error": reason});
					if let Some(resets) = resets_at_unix {
						payload["resetsAtUnix"] = json!(resets);
					}
					if let Some(retry) = retry_after_secs {
						payload["retryAfterSecs"] = json!(retry);
					}
					answered(payload);
				}
				_ => {}
			}
			return Err(error);
		}
	};
	#[cfg(feature = "process")]
	if let Some(meta) = &response.meta
		&& let Some(usage) = crate::usage::extract_usage_from_meta(meta)
	{
		(observations.observe)(TurnEvent::Usage(usage));
	}
	answered(json!({"phase": "response", "stopReason": response.stop_reason}));
	Ok(response.stop_reason)
}

enum Prepared {
	Prompt(SessionId, String),
	Complete(Outcome),
}

async fn setup<F: Fn(TurnEvent) + Sync>(
	connection: &ConnectionTo<Agent>,
	request: Request,
	provisions: Provisions,
	observations: &Observations<F>,
) -> Result<Prepared, TurnError> {
	let Provisions {
		cwd,
		gateway,
		mode,
		mcp_servers,
		mut skipped_servers,
		..
	} = provisions;
	let observe = &observations.observe;
	let client_info = Implementation::new("aidash", env!("CARGO_PKG_VERSION")).title("Aidash");
	let mut auth_capabilities = AuthCapabilities::new().terminal(matches!(
		request,
		Request::InspectAuthentication | Request::Authenticate { .. }
	));
	if gateway.is_some() {
		let mut meta = serde_json::Map::new();
		meta.insert("gateway".into(), serde_json::Value::Bool(true));
		auth_capabilities = auth_capabilities.meta(meta);
	}
	let capabilities = ClientCapabilities::new()
		.plan(PlanCapabilities::new())
		.subagents(SubagentCapabilities::new())
		.session(ClientSessionCapabilities::new().compaction(CompactionCapabilities::new()))
		.auth(auth_capabilities);
	let initialized = connection
		.send_request(
			InitializeRequest::new(ProtocolVersion::V1)
				.client_info(client_info)
				.client_capabilities(capabilities),
		)
		.block_task()
		.await?;
	if initialized.protocol_version != ProtocolVersion::V1 {
		return Err(TurnError::UnsupportedVersion(initialized.protocol_version));
	}
	observe(TurnEvent::Initialized {
		name: initialized
			.agent_info
			.as_ref()
			.map(|agent| agent.name.clone()),
		version: initialized.agent_info.map(|agent| agent.version),
	});
	let methods: Vec<_> = initialized
		.auth_methods
		.iter()
		.filter_map(|method| {
			let flow = match method {
				AuthMethod::Agent(_) => AuthenticationFlow::Agent,
				AuthMethod::Terminal(_) => AuthenticationFlow::Terminal,
				_ => return None,
			};
			let id = method.id().0.as_ref();
			(!id.is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)).then(|| {
				AuthenticationMethod {
					id: id.to_owned(),
					flow,
				}
			})
		})
		.take(32)
		.collect();
	if !methods.is_empty() {
		observe(TurnEvent::AuthenticationMethods(methods));
	}
	let (existing, prompt) = match request {
		Request::InspectAuthentication => {
			return Ok(Prepared::Complete(Outcome::AuthenticationInspected));
		}
		Request::Authenticate { method } => {
			match initialized
				.auth_methods
				.iter()
				.find(|option| option.id() == &method)
			{
				Some(AuthMethod::Agent(_)) => {}
				Some(AuthMethod::Terminal(_)) => {
					return Err(TurnError::InteractiveAuthenticationRequired);
				}
				_ => return Err(TurnError::AuthenticationUnavailable),
			}
			connection
				.send_request(AuthenticateRequest::new(method))
				.block_task()
				.await?;
			return Ok(Prepared::Complete(Outcome::Authenticated));
		}
		Request::Prompt {
			session,
			text,
			model,
		} => (session, Some((text, model))),
		Request::RecoverHistory { session } => (Some(session), None),
	};
	if let Some(gateway) = gateway {
		connection
			.send_request(AuthenticateRequest::new("gateway").meta(gateway.into_meta()))
			.block_task()
			.await?;
	}
	let offered = &initialized.agent_capabilities;
	// Antigravity connects to HTTP servers without announcing that it can, so
	// only SSE depends on the announcement.
	let (mcp_servers, unsupported): (Vec<_>, Vec<_>) = mcp_servers
		.into_iter()
		.partition(|server| !matches!(server, McpServer::Sse(_)) || offered.mcp_capabilities.sse);
	for server in unsupported {
		if let McpServer::Sse(server) = server {
			skipped_servers.push(SkippedServer {
				server: server.name,
				reason: "sse_unsupported",
			});
		}
	}
	let (id, mut options) = if let Some(id) = existing {
		observations.records.open(&id);
		let restoring = Restoration {
			id: id.clone(),
			cwd,
			mcp_servers,
			history_only: prompt.is_none(),
		};
		let options = restore(connection, offered, restoring, &observations.replay).await?;
		observe(TurnEvent::SessionRestored(id.clone()));
		(id, options)
	} else {
		let opened = connection
			.send_request(NewSessionRequest::new(cwd).mcp_servers(mcp_servers))
			.block_task()
			.await?;
		let id = opened.session_id;
		observations.records.open(&id);
		observe(TurnEvent::SessionStarted(id.clone()));
		(id, opened.config_options.unwrap_or_default())
	};
	for skipped in skipped_servers {
		observations.record(
			&id,
			RecordSource::Client,
			"mcp_server_skipped",
			json!(skipped),
		);
	}
	let Some((text, model)) = prompt else {
		return Ok(Prepared::Complete(Outcome::HistoryReplayed));
	};
	if let Some(model) = &model {
		match MODEL.choose(connection, &id, &mut options, model).await? {
			Choice::Confirmed => {}
			Choice::Unconfirmed => return Err(TurnError::ModelUnconfirmed),
			Choice::Unavailable => return Err(TurnError::ModelUnavailable),
		}
	}
	if let Some(mode) = mode
		&& MODE
			.choose(connection, &id, &mut options, &mode.into())
			.await? != Choice::Confirmed
	{
		return Err(TurnError::PermissionModeUnavailable);
	}
	if let Some((_, model)) = MODEL.find(&options) {
		let model = model.current_value.clone();
		observations.record(
			&id,
			RecordSource::Live,
			"model_reported",
			json!({"model": &model}),
		);
		observe(TurnEvent::ModelReported(model));
	}
	Ok(Prepared::Prompt(id, text))
}

struct Restoration {
	id: SessionId,
	cwd: PathBuf,
	mcp_servers: Vec<McpServer>,
	history_only: bool,
}

async fn restore(
	connection: &ConnectionTo<Agent>,
	capabilities: &AgentCapabilities,
	session: Restoration,
	replay: &AtomicBool,
) -> Result<Vec<SessionConfigOption>, TurnError> {
	let Restoration {
		id,
		cwd,
		mcp_servers,
		history_only,
	} = session;
	if !history_only && capabilities.session_capabilities.resume.is_some() {
		let response = connection
			.send_request(ResumeSessionRequest::new(id, cwd).mcp_servers(mcp_servers))
			.block_task()
			.await?;
		return Ok(response.config_options.unwrap_or_default());
	}
	if !capabilities.load_session {
		return Err(if history_only {
			TurnError::HistoryUnsupported
		} else {
			TurnError::RestorationUnsupported
		});
	}
	replay.store(true, Ordering::Relaxed);
	let response = connection
		.send_request(LoadSessionRequest::new(id, cwd).mcp_servers(mcp_servers))
		.block_task()
		.await?;
	replay.store(false, Ordering::Relaxed);
	Ok(response.config_options.unwrap_or_default())
}

/// One of the session's select options, known by its category or, where the
/// agent sends none, by its id.
struct Selector {
	category: SessionConfigOptionCategory,
	id: &'static str,
}

const MODEL: Selector = Selector {
	category: SessionConfigOptionCategory::Model,
	id: "model",
};
const MODE: Selector = Selector {
	category: SessionConfigOptionCategory::Mode,
	id: "mode",
};

#[derive(PartialEq, Eq)]
enum Choice {
	Confirmed,
	Unconfirmed,
	Unavailable,
}

impl Selector {
	fn find<'a>(
		&self,
		options: &'a [SessionConfigOption],
	) -> Option<(&'a SessionConfigId, &'a SessionConfigSelect)> {
		options.iter().find_map(|option| {
			let matches = match &option.category {
				Some(category) => *category == self.category,
				None => option.id.0.as_ref() == self.id,
			};
			match &option.kind {
				SessionConfigKind::Select(select) if matches => Some((&option.id, select)),
				_ => None,
			}
		})
	}

	/// Select `wanted`. `options` becomes what the agent then reports.
	async fn choose(
		&self,
		connection: &ConnectionTo<Agent>,
		session: &SessionId,
		options: &mut Vec<SessionConfigOption>,
		wanted: &SessionConfigValueId,
	) -> Result<Choice, TurnError> {
		let Some((id, select)) = self.find(options) else {
			return Ok(Choice::Unavailable);
		};
		if select.current_value == *wanted {
			return Ok(Choice::Confirmed);
		}
		let available = match &select.options {
			SessionConfigSelectOptions::Ungrouped(options) => {
				options.iter().any(|option| option.value == *wanted)
			}
			SessionConfigSelectOptions::Grouped(groups) => groups
				.iter()
				.flat_map(|group| &group.options)
				.any(|option| option.value == *wanted),
			_ => false,
		};
		if !available {
			return Ok(Choice::Unavailable);
		}
		let request =
			SetSessionConfigOptionRequest::new(session.clone(), id.clone(), wanted.clone());
		*options = connection
			.send_request(request)
			.block_task()
			.await?
			.config_options;
		let confirmed = self
			.find(options)
			.is_some_and(|(_, select)| select.current_value == *wanted);
		Ok(if confirmed {
			Choice::Confirmed
		} else {
			Choice::Unconfirmed
		})
	}
}

fn observation(update: SessionUpdate, source: UpdateSource) -> Option<Observation> {
	match update {
		SessionUpdate::UserMessageChunk(chunk) if source == UpdateSource::Replayed => {
			match chunk.content {
				ContentBlock::Text(content) => Some(Observation::RequestText(content.text)),
				_ => None,
			}
		}
		SessionUpdate::AgentMessageChunk(chunk) => match chunk.content {
			ContentBlock::Text(content) => Some(Observation::Message(content.text)),
			_ => None,
		},
		SessionUpdate::ToolCall(call) => Some(Observation::Tool {
			id: call.tool_call_id,
			name: call.name,
			status: Some(call.status),
		}),
		SessionUpdate::ToolCallUpdate(update) => Some(Observation::Tool {
			id: update.tool_call_id,
			name: update.fields.name,
			status: update.fields.status,
		}),
		SessionUpdate::UsageUpdate(usage) => Some(Observation::ContextUsage {
			used: usage.used,
			size: usage.size,
		}),
		_ => None,
	}
}

#[cfg(test)]
mod tests;
