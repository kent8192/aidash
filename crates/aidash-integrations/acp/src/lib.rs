//! ACP v1 over caller-owned streams. The caller owns isolation and process lifetime.

use std::{
	collections::{BTreeMap, HashSet},
	fmt, io,
	net::Ipv6Addr,
	path::PathBuf,
	sync::{
		Arc, Mutex, OnceLock,
		atomic::{AtomicBool, Ordering},
	},
	time::Duration,
};

pub use agent_client_protocol::v1::schema::StopReason;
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

/// What an External Agent harness asks permission for. Nothing secret: the
/// raw tool input is not carried.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PermissionQuery {
	/// The ACP tool kind (`read`, `edit`, `execute`, ...), if the harness sent one.
	pub kind: Option<String>,
	pub title: Option<String>,
	pub locations: Vec<String>,
}

impl PermissionQuery {
	/// Read the kind, title and locations from a tool call as it went on the wire.
	fn of(tool_call: &serde_json::Value) -> Self {
		Self {
			kind: tool_call["kind"].as_str().map(str::to_owned),
			title: tool_call["title"].as_str().map(str::to_owned),
			locations: tool_call["locations"]
				.as_array()
				.into_iter()
				.flatten()
				.filter_map(|location| location["path"].as_str().map(str::to_owned))
				.take(16)
				.collect(),
		}
	}
}

/// The only two answers. `AllowOnce` is given only by an allow decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionDecision {
	AllowOnce,
	RejectOnce,
}

/// Decides a permission request of the root session. An implementation that
/// cannot decide (timeout, stopped job, broken channel) answers `RejectOnce`.
pub trait PermissionBroker: Send + Sync + 'static {
	fn decide(
		&self,
		query: PermissionQuery,
	) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionDecision> + Send + '_>>;
}

#[cfg(any(feature = "history", feature = "process"))]
mod capture;
#[cfg(feature = "history")]
pub mod history;
#[cfg(feature = "process")]
pub mod process;
mod records;
#[cfg(feature = "process")]
pub mod stdio_permissions;
pub use records::{ExternalAgentRecord, RecordSource};
use records::{RecordSequence, payload_without_meta, update_payload};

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
	Update {
		source: UpdateSource,
		update: Observation,
	},
}

struct Observations<F> {
	session: OnceLock<SessionId>,
	children: Mutex<HashSet<SessionId>>,
	replay: AtomicBool,
	sequence: RecordSequence,
	observe: F,
}

impl<F> Observations<F> {
	fn owns_update(&self, notification: &SessionNotification, root: bool) -> bool {
		let mut children = self.children.lock().expect("ACP session observations");
		if !root && !children.contains(&notification.session_id) {
			return false;
		}
		if let SessionUpdate::SubagentUpdate(child) = &notification.update {
			children.insert(child.session_id.clone());
		}
		true
	}
}

macro_rules! record_terminal {
	($builder:ident, $observations:ident, $kind:ty, $method:literal, |$request:ident| $data:expr) => {{
		let observations = Arc::clone(&$observations);
		$builder.on_receive_request(
			async move |$request: $kind, responder, _| {
				if observations.session.get() != Some(&$request.session_id) {
					return responder.respond_with_error(agent_client_protocol::Error::invalid_params());
				}
				responder.respond_with_error(agent_client_protocol::Error::method_not_found())?;
				observations.sequence.emit(
					&observations.observe,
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

/// Internal HTTP gateway configuration for Enterprise Claude Code jobs.
#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayConfig {
	pub base_url: String,
	pub headers: BTreeMap<String, String>,
}

impl fmt::Debug for GatewayConfig {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		let redacted: BTreeMap<&str, &str> = self
			.headers
			.keys()
			.map(|key| (key.as_str(), "<redacted>"))
			.collect();
		formatter
			.debug_struct("GatewayConfig")
			.field("base_url", &self.base_url)
			.field("headers", &redacted)
			.finish()
	}
}

impl GatewayConfig {
	/// Validate URL and header constraints and return the host for `NO_PROXY`.
	pub fn validate(&self) -> Result<String, &'static str> {
		if self.base_url.is_empty()
			|| self.base_url.len() > 2048
			|| self
				.base_url
				.chars()
				.any(|ch| ch.is_control() || ch.is_whitespace())
		{
			return Err("invalid gateway base_url");
		}
		let rest = self
			.base_url
			.strip_prefix("http://")
			.or_else(|| self.base_url.strip_prefix("https://"))
			.ok_or("gateway base_url must use http:// or https://")?;
		let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
		let authority = &rest[..authority_end];
		let suffix = &rest[authority_end..];
		if authority.is_empty() || authority.contains('@') || suffix.starts_with(['?', '#']) {
			return Err("invalid gateway base_url authority");
		}
		let host = if let Some(after_open) = authority.strip_prefix('[') {
			let close = after_open
				.find(']')
				.ok_or("invalid IPv6 host in gateway base_url")?;
			let ipv6 = &after_open[..close];
			ipv6.parse::<Ipv6Addr>()
				.map_err(|_| "invalid IPv6 host in gateway base_url")?;
			let tail = &after_open[close + 1..];
			if !tail.is_empty() {
				let port_str = tail
					.strip_prefix(':')
					.ok_or("invalid port in gateway base_url")?;
				let port: u16 = port_str
					.parse()
					.map_err(|_| "invalid port in gateway base_url")?;
				if port == 0 {
					return Err("invalid port in gateway base_url");
				}
			}
			ipv6.to_owned()
		} else {
			let (host_part, port_part) = match authority.rsplit_once(':') {
				Some((h, p)) => (h, Some(p)),
				None => (authority, None),
			};
			if host_part.is_empty()
				|| host_part.contains(':')
				|| !host_part
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
			{
				return Err("invalid host in gateway base_url");
			}
			if let Some(port_str) = port_part {
				let port: u16 = port_str
					.parse()
					.map_err(|_| "invalid port in gateway base_url")?;
				if port == 0 {
					return Err("invalid port in gateway base_url");
				}
			}
			host_part.to_owned()
		};
		if self.headers.is_empty() || self.headers.len() > 8 {
			return Err("gateway headers must contain 1..=8 entries");
		}
		for (name, value) in &self.headers {
			if name.is_empty() || name.len() > 128 || !is_valid_header_name(name) {
				return Err("invalid gateway header name");
			}
			if value.len() > 4096 || value.chars().any(char::is_control) {
				return Err("invalid gateway header value");
			}
		}
		Ok(host)
	}
}

fn is_valid_header_name(name: &str) -> bool {
	name.bytes().all(|b| {
		b.is_ascii_alphanumeric()
			|| matches!(
				b,
				b'!' | b'#'
					| b'$' | b'%' | b'&'
					| b'\'' | b'*' | b'+'
					| b'-' | b'.' | b'^'
					| b'_' | b'`' | b'|'
					| b'~'
			)
	})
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
	exchange_with_gateway(
		agent_stdin,
		agent_stdout,
		cwd,
		request,
		None,
		timeout,
		cancel,
		observe,
	)
	.await
}

/// Exchanges one prompt or restores its history, authenticating via an internal
/// gateway when provided. Every permission request is rejected.
#[allow(clippy::too_many_arguments)]
pub async fn exchange_with_gateway(
	agent_stdin: impl AsyncWrite + Send + Unpin + 'static,
	agent_stdout: impl AsyncRead + Send + Unpin + 'static,
	cwd: PathBuf,
	request: Request,
	gateway: Option<GatewayConfig>,
	timeout: Duration,
	cancel: CancellationToken,
	observe: impl Fn(TurnEvent) + Send + Sync + 'static,
) -> Result<Outcome, TurnError> {
	exchange_with_permissions(
		agent_stdin,
		agent_stdout,
		cwd,
		request,
		gateway,
		None,
		timeout,
		cancel,
		observe,
	)
	.await
}

/// As [`exchange_with_gateway`], answering the root session's permission
/// requests through `permissions` when given. Without a broker, or when the
/// broker does not allow, the request is rejected.
#[allow(clippy::too_many_arguments)]
pub async fn exchange_with_permissions(
	agent_stdin: impl AsyncWrite + Send + Unpin + 'static,
	agent_stdout: impl AsyncRead + Send + Unpin + 'static,
	cwd: PathBuf,
	request: Request,
	gateway: Option<GatewayConfig>,
	permissions: Option<Arc<dyn PermissionBroker>>,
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
		session: OnceLock::new(),
		children: Mutex::default(),
		replay: AtomicBool::new(false),
		sequence: RecordSequence::default(),
		observe,
	});
	let updates = Arc::clone(&observations);
	let permissions_seen = Arc::clone(&observations);
	let broker = permissions;
	// A follow-up prompt may restore its session through `session/load`. The
	// earlier exchanges already hold that history, so only a history-only
	// recovery records what the agent replays; otherwise the replay would use up
	// this exchange's record budget before the prompt runs.
	let records_replay = matches!(request, Request::RecoverHistory { .. });

	let builder = Client
		.v1()
		.on_receive_notification(
			async move |notification: SessionNotification, _| {
				let root = updates.session.get() == Some(&notification.session_id);
				if !updates.owns_update(&notification, root) {
					return Ok(());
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
					updates.sequence.emit(
						&updates.observe,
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
				if root && let Some(update) = observation(notification.update, source) {
					(updates.observe)(TurnEvent::Update { source, update });
				}
				Ok(())
			},
			on_receive_notification!(),
		)
		.on_receive_request(
			async move |request: RequestPermissionRequest, responder, _| {
				if permissions_seen.session.get() != Some(&request.session_id) {
					return responder
						.respond_with_error(agent_client_protocol::Error::invalid_params());
				}
				let decision = match (&broker, payload_without_meta(&request.tool_call)) {
					(Some(broker), Some(tool_call)) => {
						broker.decide(PermissionQuery::of(&tool_call)).await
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
				permissions_seen.sequence.emit(
					&permissions_seen.observe,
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
		let setup = setup(
			&connection,
			cwd,
			request,
			gateway,
			&observations.session,
			&observations.replay,
			&observations.observe,
		);
		let prepared = tokio::select! {
			biased;
			_ = cancel.cancelled() => return Ok(Err(TurnError::CancelledBeforePrompt)),
			result = setup => result,
		};
		let (id, text) = match prepared {
			Ok(Prepared::Prompt(id, text)) => (id, text),
			Ok(Prepared::Complete(outcome)) => return Ok(Ok(outcome)),
			Err(error) => return Ok(Err(error)),
		};
		if cancel.is_cancelled() {
			return Ok(Err(TurnError::CancelledBeforePrompt));
		}
		let prompt = vec![ContentBlock::Text(TextContent::new(text))];
		let payload = json!({"phase": "queued", "prompt": &prompt});
		let response = connection
			.send_request(PromptRequest::new(id.clone(), prompt))
			.block_task();
		observations.sequence.emit(
			&observations.observe,
			&id,
			RecordSource::Client,
			"session/prompt",
			payload,
		);
		tokio::pin!(response);
		(observations.observe)(TurnEvent::PromptQueued);
		let response = tokio::select! {
			biased;
			response = &mut response => response,
			_ = cancel.cancelled() => {
				connection.send_notification(CancelNotification::new(id.clone()))?;
				(observations.observe)(TurnEvent::CancellationRequested);
				response.await
			},
		};
		let response = match response {
			Ok(response) => response,
			Err(error) => {
				let error = TurnError::from(error);
				match &error {
					TurnError::AllowanceExhausted { resets_at_unix } => {
						observations.sequence.emit(
							&observations.observe,
							&id,
							RecordSource::Live,
							"session/prompt",
							json!({"phase": "response", "error": "allowance_exhausted", "resetsAtUnix": resets_at_unix}),
						);
					}
					TurnError::RateLimited { retry_after_secs } => {
						observations.sequence.emit(
							&observations.observe,
							&id,
							RecordSource::Live,
							"session/prompt",
							json!({"phase": "response", "error": "rate_limited", "retryAfterSecs": retry_after_secs}),
						);
					}
					TurnError::ApiKeyRejected => {
						observations.sequence.emit(
							&observations.observe,
							&id,
							RecordSource::Live,
							"session/prompt",
							json!({"phase": "response", "error": "api_key_rejected"}),
						);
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
						observations.sequence.emit(
							&observations.observe,
							&id,
							RecordSource::Live,
							"session/prompt",
							payload,
						);
					}
					_ => {}
				}
				return Ok(Err(error));
			}
		};
		observations.sequence.emit(
			&observations.observe,
			&id,
			RecordSource::Live,
			"session/prompt",
			json!({"phase": "response", "stopReason": response.stop_reason}),
		);
		Ok(Ok(Outcome::Prompt(response.stop_reason)))
	});

	tokio::time::timeout(timeout, turn)
		.await
		.map_err(|_| TurnError::TimedOut)?
		.map_err(TurnError::from)?
}

enum Prepared {
	Prompt(SessionId, String),
	Complete(Outcome),
}

async fn setup(
	connection: &ConnectionTo<Agent>,
	cwd: PathBuf,
	request: Request,
	gateway: Option<GatewayConfig>,
	session: &OnceLock<SessionId>,
	replay: &AtomicBool,
	observe: &(impl Fn(TurnEvent) + Sync),
) -> Result<Prepared, TurnError> {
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
		let mut gateway_meta = serde_json::Map::new();
		gateway_meta.insert(
			"baseUrl".into(),
			serde_json::Value::String(gateway.base_url),
		);
		let headers = gateway
			.headers
			.into_iter()
			.map(|(k, v)| (k, serde_json::Value::String(v)))
			.collect();
		gateway_meta.insert("headers".into(), serde_json::Value::Object(headers));
		let mut meta = serde_json::Map::new();
		meta.insert("gateway".into(), serde_json::Value::Object(gateway_meta));
		connection
			.send_request(AuthenticateRequest::new("gateway").meta(meta))
			.block_task()
			.await?;
	}
	let (id, options) = if let Some(id) = existing {
		session.get_or_init(|| id.clone());
		let options = restore(
			connection,
			&initialized.agent_capabilities,
			id.clone(),
			cwd,
			prompt.is_none(),
			replay,
		)
		.await?;
		observe(TurnEvent::SessionRestored(id.clone()));
		(id, options)
	} else {
		let opened = connection
			.send_request(NewSessionRequest::new(cwd))
			.block_task()
			.await?;
		let id = opened.session_id;
		session.get_or_init(|| id.clone());
		observe(TurnEvent::SessionStarted(id.clone()));
		(id, opened.config_options.unwrap_or_default())
	};
	let Some((text, model)) = prompt else {
		return Ok(Prepared::Complete(Outcome::HistoryReplayed));
	};
	if let Some(model) = choose_model(connection, &id, &options, model).await? {
		observe(TurnEvent::ModelReported(model));
	}
	Ok(Prepared::Prompt(id, text))
}

async fn restore(
	connection: &ConnectionTo<Agent>,
	capabilities: &AgentCapabilities,
	id: SessionId,
	cwd: PathBuf,
	history_only: bool,
	replay: &AtomicBool,
) -> Result<Vec<SessionConfigOption>, TurnError> {
	if !history_only && capabilities.session_capabilities.resume.is_some() {
		let response = connection
			.send_request(ResumeSessionRequest::new(id, cwd))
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
		.send_request(LoadSessionRequest::new(id, cwd))
		.block_task()
		.await?;
	replay.store(false, Ordering::Relaxed);
	Ok(response.config_options.unwrap_or_default())
}

fn model_selector(
	options: &[SessionConfigOption],
) -> Option<(&SessionConfigId, &SessionConfigSelect)> {
	options.iter().find_map(|option| {
		let is_model = option.category == Some(SessionConfigOptionCategory::Model)
			|| option.category.is_none() && option.id.0.as_ref() == "model";
		match &option.kind {
			SessionConfigKind::Select(select) if is_model => Some((&option.id, select)),
			_ => None,
		}
	})
}

async fn choose_model(
	connection: &ConnectionTo<Agent>,
	id: &SessionId,
	options: &[SessionConfigOption],
	wanted: Option<SessionConfigValueId>,
) -> Result<Option<SessionConfigValueId>, TurnError> {
	let selector = model_selector(options);
	let Some(wanted) = wanted else {
		return Ok(selector.map(|(_, select)| select.current_value.clone()));
	};
	let (config_id, select) = selector.ok_or(TurnError::ModelUnavailable)?;
	if select.current_value == wanted {
		return Ok(Some(wanted));
	}
	let available = match &select.options {
		SessionConfigSelectOptions::Ungrouped(options) => {
			options.iter().any(|option| option.value == wanted)
		}
		SessionConfigSelectOptions::Grouped(groups) => groups
			.iter()
			.flat_map(|group| &group.options)
			.any(|option| option.value == wanted),
		_ => false,
	};
	if !available {
		return Err(TurnError::ModelUnavailable);
	}
	let response = connection
		.send_request(SetSessionConfigOptionRequest::new(
			id.clone(),
			config_id.clone(),
			wanted.clone(),
		))
		.block_task()
		.await?;
	if !model_selector(&response.config_options)
		.is_some_and(|(_, select)| select.current_value == wanted)
	{
		return Err(TurnError::ModelUnconfirmed);
	}
	Ok(Some(wanted))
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
