//! Streamable HTTP MCP protocol (`2026-07-28` and `2025-11-25`), multi-Pod `Mcp-Session-Id`
//! persistence in PostgreSQL, MCP tasks (`tasks/*`), and SSE `elicitation/create` delivery (ADR 0297).

use super::{
	auth::{ToolError, resolve_workspace},
	elicitation::{self, ElicitPrompt},
	instructions::INSTRUCTIONS,
	run_with_outside,
	tools::{
		self, MAX_WAIT_SECONDS,
		prompts::{
			ConsentDecisionInput, JudgeQuestionAnswer, RunQuestionAnswer, commit_consent_decision,
			commit_judge_question_answer, commit_run_question_answer,
		},
		tasks::{WaitTaskArgs, parse_stream_cursor, wait_snapshot},
	},
};
use crate::{
	Result, Store,
	database::{
		lock_order::{self, SortedIds},
		scope::DatabaseScope::Global,
	},
	http::{Request, ResponseBody},
	identity::mcp_token::AuthenticatedMcpClient,
	models::{McpClientSessions, McpProtocolSessions},
};
use aidash_application::OutsideTx;
use aidash_domain::{McpAnswerSource, TaskId, TaskStatus, WorkspaceId};
use bytes::Bytes;
use chrono::{DateTime, Duration, Utc};
use http::{HeaderMap, HeaderValue, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::{Response, body::Frame};
use reinhardt::db::orm::Model;
use serde_json::{Value, json};
use std::{
	convert::Infallible,
	time::{Duration as StdDuration, Instant},
};
use uuid::Uuid;

pub const PROTOCOL_LATEST: &str = "2026-07-28";
pub const PROTOCOL_PREVIOUS: &str = "2025-11-25";
const SESSION_TTL_HOURS: i64 = 24;
const DEFAULT_MCP_TASK_TTL_MS: u64 = 3_600_000;

#[derive(Clone, Debug)]
struct ProtocolSession {
	id: Uuid,
	protocol_version: String,
	elicitation_enabled: bool,
	#[allow(dead_code)]
	tasks_enabled: bool,
	state_json: Value,
}

enum SessionLookupError {
	MissingHeader,
	NotFound,
}

pub fn json_response(status: StatusCode, headers: HeaderMap, body: Value) -> ResponseBody {
	let bytes = Bytes::from(serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec()));
	let mut out = Response::new(Full::new(bytes).boxed_unsync());
	*out.status_mut() = status;
	*out.headers_mut() = headers;
	out.headers_mut()
		.insert("content-type", HeaderValue::from_static("application/json"));
	out.headers_mut()
		.insert("cache-control", HeaderValue::from_static("no-store"));
	out.headers_mut().insert(
		"x-content-type-options",
		HeaderValue::from_static("nosniff"),
	);
	out
}

pub fn empty_response(status: StatusCode, headers: HeaderMap) -> ResponseBody {
	let mut out = Response::new(Full::new(Bytes::new()).boxed_unsync());
	*out.status_mut() = status;
	*out.headers_mut() = headers;
	out.headers_mut()
		.insert("cache-control", HeaderValue::from_static("no-store"));
	out.headers_mut().insert(
		"x-content-type-options",
		HeaderValue::from_static("nosniff"),
	);
	out
}

fn sse_response(
	session_id: Uuid,
	protocol_version: &str,
	frames: impl futures_util::Stream<Item = std::result::Result<Frame<Bytes>, Infallible>>
	+ Send
	+ 'static,
) -> ResponseBody {
	let mut out = Response::new(StreamBody::new(frames).boxed_unsync());
	let headers = out.headers_mut();
	headers.insert(
		"content-type",
		HeaderValue::from_static("text/event-stream"),
	);
	headers.insert("cache-control", HeaderValue::from_static("no-store"));
	headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
	headers.insert(
		"x-content-type-options",
		HeaderValue::from_static("nosniff"),
	);
	if let Ok(val) = HeaderValue::from_str(&session_id.to_string()) {
		headers.insert("mcp-session-id", val);
	}
	if let Ok(val) = HeaderValue::from_str(protocol_version) {
		headers.insert("mcp-protocol-version", val);
	}
	out
}

fn accepts_sse(headers: &HeaderMap) -> bool {
	headers
		.get("accept")
		.and_then(|v| v.to_str().ok())
		.is_some_and(|accept| accept.contains("text/event-stream"))
}

fn session_headers(session_id: Uuid, protocol_version: &str) -> HeaderMap {
	let mut headers = HeaderMap::new();
	if let Ok(val) = HeaderValue::from_str(&session_id.to_string()) {
		headers.insert("mcp-session-id", val);
	}
	if let Ok(val) = HeaderValue::from_str(protocol_version) {
		headers.insert("mcp-protocol-version", val);
	}
	headers
}

fn extract_session_id(headers: &HeaderMap) -> std::result::Result<Uuid, SessionLookupError> {
	let Some(raw) = headers.get("mcp-session-id").and_then(|v| v.to_str().ok()) else {
		return Err(SessionLookupError::MissingHeader);
	};
	let trimmed = raw.trim();
	if trimmed.is_empty() {
		return Err(SessionLookupError::MissingHeader);
	}
	Uuid::parse_str(trimmed).map_err(|_| SessionLookupError::NotFound)
}

fn session_error_response(err: SessionLookupError) -> ResponseBody {
	match err {
		SessionLookupError::MissingHeader => json_response(
			StatusCode::BAD_REQUEST,
			HeaderMap::new(),
			json!({ "error": "missing Mcp-Session-Id header" }),
		),
		SessionLookupError::NotFound => json_response(
			StatusCode::NOT_FOUND,
			HeaderMap::new(),
			json!({ "error": "unknown or expired MCP session" }),
		),
	}
}

fn rpc_ok(id: Value, result: Value) -> Value {
	json!({
		"jsonrpc": "2.0",
		"id": id,
		"result": result,
	})
}

fn rpc_err(id: Value, code: i32, message: impl Into<String>) -> Value {
	json!({
		"jsonrpc": "2.0",
		"id": id,
		"error": {
			"code": code,
			"message": message.into(),
		}
	})
}

fn negotiate_version(params: &Value) -> &'static str {
	match params.get("protocolVersion").and_then(Value::as_str) {
		Some(PROTOCOL_LATEST) => PROTOCOL_LATEST,
		_ => PROTOCOL_PREVIOUS,
	}
}

async fn create_session(
	store: &Store,
	outside: &mut OutsideTx,
	client_session_id: Uuid,
	protocol_version: &str,
	elicitation_enabled: bool,
	tasks_enabled: bool,
) -> Result<ProtocolSession> {
	let id = Uuid::new_v4();
	let version = protocol_version.to_owned();
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let now = Utc::now();
			let state_json = json!({
				"elicitations": {},
				"mcp_tasks": {},
				"elicited_prompts": [],
			});
			let row = McpProtocolSessions {
				id,
				client_session_id,
				protocol_version: version.clone(),
				elicitation_enabled,
				tasks_enabled,
				initialized: true,
				state_json: state_json.clone(),
				created_at: now,
				updated_at: now,
				expires_at: now + Duration::hours(SESSION_TTL_HOURS),
			};
			row.add(tx).await?;
			Ok(ProtocolSession {
				id,
				protocol_version: version,
				elicitation_enabled,
				tasks_enabled,
				state_json,
			})
		})
		.await
}

async fn load_and_touch_session(
	store: &Store,
	outside: &mut OutsideTx,
	session_id: Uuid,
	client_session_id: Uuid,
) -> Result<Option<ProtocolSession>> {
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::McpProtocolSessions, lock_order::Update>(
				tx,
				SortedIds::new([session_id]),
			)
			.await?;
			let Some(mut row) = McpProtocolSessions::objects()
				.filter(McpProtocolSessions::field_id().eq(session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(None);
			};
			let now = Utc::now();
			if row.client_session_id != client_session_id || row.expires_at <= now {
				return Ok(None);
			}
			row.updated_at = now;
			row.expires_at = now + Duration::hours(SESSION_TTL_HOURS);
			let session = ProtocolSession {
				id: row.id,
				protocol_version: row.protocol_version.clone(),
				elicitation_enabled: row.elicitation_enabled,
				tasks_enabled: row.tasks_enabled,
				state_json: row.state_json.clone(),
			};
			row.put(tx).await?;
			Ok(Some(session))
		})
		.await
}

async fn mark_session_initialized(
	store: &Store,
	outside: &mut OutsideTx,
	session_id: Uuid,
	client_session_id: Uuid,
) -> Result<()> {
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::McpProtocolSessions, lock_order::Update>(
				tx,
				SortedIds::new([session_id]),
			)
			.await?;
			if let Some(mut row) = McpProtocolSessions::objects()
				.filter(McpProtocolSessions::field_id().eq(session_id))
				.all_with_executor(tx)
				.await?
				.pop() && row.client_session_id == client_session_id
			{
				let now = Utc::now();
				row.initialized = true;
				row.updated_at = now;
				row.expires_at = now + Duration::hours(SESSION_TTL_HOURS);
				row.put(tx).await?;
			}
			Ok(())
		})
		.await
}

async fn delete_session(
	store: &Store,
	outside: &mut OutsideTx,
	session_id: Uuid,
	client_session_id: Uuid,
) -> Result<bool> {
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::McpProtocolSessions, lock_order::Update>(
				tx,
				SortedIds::new([session_id]),
			)
			.await?;
			let Some(row) = McpProtocolSessions::objects()
				.filter(McpProtocolSessions::field_id().eq(session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(false);
			};
			let now = Utc::now();
			if row.client_session_id != client_session_id || row.expires_at <= now {
				return Ok(false);
			}
			row.remove(tx).await?;
			Ok(true)
		})
		.await
}

async fn session_still_active(
	store: &Store,
	outside: &mut OutsideTx,
	session_id: Uuid,
	client_session_id: Uuid,
) -> Result<bool> {
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			let now = Utc::now();
			let Some(client_row) = McpClientSessions::objects()
				.filter(McpClientSessions::field_id().eq(client_session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(false);
			};
			if client_row.revoked_at.is_some()
				|| client_row.expires_at <= now
				|| client_row.access_expires_at.is_none_or(|exp| exp <= now)
			{
				return Ok(false);
			}
			let Some(proto) = McpProtocolSessions::objects()
				.filter(McpProtocolSessions::field_id().eq(session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(false);
			};
			Ok(proto.client_session_id == client_session_id && proto.expires_at > now)
		})
		.await
}

struct McpTaskRecord {
	task_id: TaskId,
	workspace_id: WorkspaceId,
	ttl_ms: u64,
	created_at: DateTime<Utc>,
}

/// Record an MCP task mapping in `McpProtocolSessions.state_json["mcp_tasks"]`.
async fn record_mcp_task(
	store: &Store,
	outside: &mut OutsideTx,
	protocol_session_id: Uuid,
	client_session_id: Uuid,
	record: McpTaskRecord,
) -> Result<()> {
	store
		.pool
		.atomic_with(outside, &Global, async |tx| {
			lock_order::lock_rows::<lock_order::McpProtocolSessions, lock_order::Update>(
				tx,
				SortedIds::new([protocol_session_id]),
			)
			.await?;
			let Some(mut row) = McpProtocolSessions::objects()
				.filter(McpProtocolSessions::field_id().eq(protocol_session_id))
				.all_with_executor(tx)
				.await?
				.pop()
			else {
				return Ok(());
			};
			if row.client_session_id != client_session_id {
				return Ok(());
			}
			if !row.state_json.is_object() {
				row.state_json = json!({});
			}
			let map = row.state_json.as_object_mut().expect("object");
			if !map.get("mcp_tasks").is_some_and(Value::is_object) {
				map.insert("mcp_tasks".into(), json!({}));
			}
			map.get_mut("mcp_tasks")
				.and_then(Value::as_object_mut)
				.expect("mcp_tasks")
				.insert(
					record.task_id.to_string(),
					json!({
						"task_id": record.task_id,
						"workspace_id": record.workspace_id,
						"ttl": record.ttl_ms,
						"created_at": record.created_at,
					}),
				);
			let now = Utc::now();
			row.updated_at = now;
			row.expires_at = now + Duration::hours(SESSION_TTL_HOURS);
			row.put(tx).await?;
			Ok(())
		})
		.await
}

fn mcp_task_status(status: TaskStatus) -> (&'static str, &'static str) {
	match status {
		TaskStatus::Active => ("working", "Shared Task is active"),
		TaskStatus::WaitingForHuman => (
			"input_required",
			"Shared Task is waiting for a human decision",
		),
		TaskStatus::Completed => ("completed", "Shared Task completed"),
		TaskStatus::Stopped => ("cancelled", "Shared Task stopped"),
		TaskStatus::Failed => ("failed", "Shared Task failed"),
	}
}

fn mcp_task_object(
	task_id: TaskId,
	status: TaskStatus,
	created_at: DateTime<Utc>,
	updated_at: DateTime<Utc>,
	ttl_ms: u64,
) -> Value {
	let (mcp_status, status_message) = mcp_task_status(status);
	json!({
		"taskId": task_id.to_string(),
		"status": mcp_status,
		"statusMessage": status_message,
		"createdAt": created_at,
		"lastUpdatedAt": updated_at,
		"ttl": ttl_ms,
		"pollInterval": 2000,
	})
}

fn lookup_mcp_task_entry(
	session: &ProtocolSession,
	task_id_str: &str,
) -> Option<(WorkspaceId, TaskId, u64)> {
	let entry = session.state_json.get("mcp_tasks")?.get(task_id_str)?;
	let workspace_id: WorkspaceId =
		serde_json::from_value(entry.get("workspace_id")?.clone()).ok()?;
	let task_id: TaskId = serde_json::from_value(entry.get("task_id")?.clone()).ok()?;
	let ttl = entry
		.get("ttl")
		.and_then(Value::as_u64)
		.unwrap_or(DEFAULT_MCP_TASK_TTL_MS);
	Some((workspace_id, task_id, ttl))
}

/// Handle `GET /mcp` SSE keepalive stream.
pub async fn handle_get(
	store: Store,
	client: AuthenticatedMcpClient,
	req: Request,
) -> Result<ResponseBody> {
	let session_id = match extract_session_id(&req.headers) {
		Ok(id) => id,
		Err(err) => return Ok(session_error_response(err)),
	};
	let store_check = store.clone();
	let client_session_id = client.session_id;
	let session = run_with_outside(move |outside| {
		Box::pin(async move {
			load_and_touch_session(&store_check, outside, session_id, client_session_id).await
		})
	})
	.await?;
	let Some(session) = session else {
		return Ok(session_error_response(SessionLookupError::NotFound));
	};
	let version = session.protocol_version.clone();
	Ok(sse_response(
		session.id,
		&version,
		async_stream::stream! {
			yield Ok(Frame::data(Bytes::from_static(b": connected\n\n")));
			loop {
				tokio::time::sleep(StdDuration::from_secs(15)).await;
				let s = store.clone();
				let alive = run_with_outside(move |outside| {
					Box::pin(async move {
						session_still_active(&s, outside, session_id, client_session_id).await
					})
				})
				.await
				.unwrap_or(false);
				if !alive {
					break;
				}
				yield Ok(Frame::data(Bytes::from_static(b": keepalive\n\n")));
			}
		},
	))
}

/// Handle `DELETE /mcp` session termination.
pub async fn handle_delete(
	store: Store,
	client: AuthenticatedMcpClient,
	req: Request,
) -> Result<ResponseBody> {
	let session_id = match extract_session_id(&req.headers) {
		Ok(id) => id,
		Err(err) => return Ok(session_error_response(err)),
	};
	let client_session_id = client.session_id;
	let deleted = run_with_outside(move |outside| {
		Box::pin(
			async move { delete_session(&store, outside, session_id, client_session_id).await },
		)
	})
	.await?;
	if !deleted {
		return Ok(session_error_response(SessionLookupError::NotFound));
	}
	Ok(empty_response(StatusCode::NO_CONTENT, HeaderMap::new()))
}

/// Handle `POST /mcp` JSON-RPC 2.0 requests, notifications, client elicitation responses, and SSE streams.
pub async fn handle_post(
	store: Store,
	client: AuthenticatedMcpClient,
	req: Request,
) -> Result<ResponseBody> {
	let parsed: Value = match serde_json::from_slice(&req.body) {
		Ok(v) => v,
		Err(_) => {
			return Ok(json_response(
				StatusCode::BAD_REQUEST,
				HeaderMap::new(),
				rpc_err(Value::Null, -32700, "Parse error"),
			));
		}
	};

	let wants_stream = accepts_sse(&req.headers);

	// Fast path for single `initialize` request (does not require `Mcp-Session-Id`).
	if let Some(obj) = parsed.as_object()
		&& obj.get("method").and_then(Value::as_str) == Some("initialize")
	{
		let id = obj.get("id").cloned().unwrap_or(Value::Null);
		let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
		let version = negotiate_version(&params);
		let elicitation_enabled = params
			.get("capabilities")
			.and_then(|c| c.get("elicitation"))
			.is_some_and(Value::is_object);
		let tasks_enabled = params
			.get("capabilities")
			.and_then(|c| c.get("tasks"))
			.is_some_and(|v| !v.is_null())
			|| params
				.get("capabilities")
				.and_then(|c| c.get("experimental"))
				.and_then(|e| e.get("io.modelcontextprotocol/tasks"))
				.is_some_and(|v| !v.is_null());
		let client_session_id = client.session_id;
		let session = run_with_outside(move |outside| {
			Box::pin(async move {
				create_session(
					&store,
					outside,
					client_session_id,
					version,
					elicitation_enabled,
					tasks_enabled,
				)
				.await
			})
		})
		.await?;
		let result = initialize_result(&session.protocol_version);
		let headers = session_headers(session.id, &session.protocol_version);
		return Ok(json_response(StatusCode::OK, headers, rpc_ok(id, result)));
	}

	// All non-`initialize` requests require a valid `Mcp-Session-Id`.
	let session_id = match extract_session_id(&req.headers) {
		Ok(id) => id,
		Err(err) => return Ok(session_error_response(err)),
	};

	// Check for single streaming `wait_task` with `elicitation/create` over SSE.
	if wants_stream
		&& let Some(obj) = parsed.as_object()
		&& obj.get("method").and_then(Value::as_str) == Some("tools/call")
		&& obj.get("id").is_some()
		&& obj
			.get("params")
			.and_then(|p| p.get("name"))
			.and_then(Value::as_str)
			== Some("wait_task")
	{
		let store_check = store.clone();
		let client_session_id = client.session_id;
		let session = run_with_outside(move |outside| {
			Box::pin(async move {
				load_and_touch_session(&store_check, outside, session_id, client_session_id).await
			})
		})
		.await?;
		let Some(session) = session else {
			return Ok(session_error_response(SessionLookupError::NotFound));
		};
		if session.elicitation_enabled {
			let rpc_id = obj.get("id").cloned().unwrap_or(Value::Null);
			let args = obj
				.get("params")
				.and_then(|p| p.get("arguments"))
				.cloned()
				.unwrap_or_else(|| json!({}));
			return Ok(stream_wait_task_with_elicitation(
				store, client, session, rpc_id, args,
			));
		}
	}

	// Standard single or batch JSON-RPC 2.0 processing.
	let (is_batch, items) = match parsed {
		Value::Array(arr) => {
			if arr.is_empty() {
				return Ok(json_response(
					StatusCode::BAD_REQUEST,
					HeaderMap::new(),
					rpc_err(Value::Null, -32600, "Invalid Request: empty batch"),
				));
			}
			(true, arr)
		}
		Value::Object(_) => (false, vec![parsed]),
		_ => {
			return Ok(json_response(
				StatusCode::BAD_REQUEST,
				HeaderMap::new(),
				rpc_err(Value::Null, -32600, "Invalid Request"),
			));
		}
	};

	let outcome = run_with_outside(move |outside| {
		Box::pin(async move {
			let Some(mut session) =
				load_and_touch_session(&store, outside, session_id, client.session_id).await?
			else {
				return Ok(None);
			};
			let mut responses = Vec::new();
			for item in items {
				if let Some(reply) =
					dispatch_rpc_item(&store, outside, &client, &mut session, item).await?
				{
					responses.push(reply);
				}
			}
			Ok(Some((session, responses)))
		})
	})
	.await?;

	let Some((session, responses)) = outcome else {
		return Ok(session_error_response(SessionLookupError::NotFound));
	};

	let headers = session_headers(session.id, &session.protocol_version);
	if responses.is_empty() {
		return Ok(empty_response(StatusCode::ACCEPTED, headers));
	}
	let body = if is_batch {
		Value::Array(responses)
	} else {
		responses.into_iter().next().unwrap_or(Value::Null)
	};
	Ok(json_response(StatusCode::OK, headers, body))
}

fn initialize_result(protocol_version: &str) -> Value {
	json!({
		"protocolVersion": protocol_version,
		"capabilities": {
			"tools": {
				"listChanged": false
			},
			"tasks": {
				"list": {},
				"cancel": {},
				"requests": {
					"tools": {
						"call": {}
					}
				}
			}
		},
		"serverInfo": {
			"name": "aidash",
			"version": env!("CARGO_PKG_VERSION")
		},
		"instructions": INSTRUCTIONS
	})
}

async fn dispatch_rpc_item(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	session: &mut ProtocolSession,
	item: Value,
) -> Result<Option<Value>> {
	let Some(obj) = item.as_object() else {
		return Ok(Some(rpc_err(Value::Null, -32600, "Invalid Request")));
	};
	if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
		let id = obj.get("id").cloned().unwrap_or(Value::Null);
		return Ok(Some(rpc_err(
			id,
			-32600,
			"Invalid Request: expected jsonrpc 2.0",
		)));
	}

	let method = obj.get("method").and_then(Value::as_str);
	let id = obj.get("id").cloned();

	// Client response to a server-initiated request (e.g., `elicitation/create`).
	if method.is_none() {
		if let Some(id_val) = id
			&& (obj.contains_key("result") || obj.contains_key("error"))
			&& let Some(key) = elicitation::rpc_id_key(&id_val)
		{
			let _ = elicitation::record_client_response(
				store,
				outside,
				session.id,
				client.session_id,
				&key,
				item,
			)
			.await?;
		}
		return Ok(None);
	}

	let method = method.expect("checked above");
	let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

	// JSON-RPC Notification (no `id`).
	let Some(id) = id else {
		if method == "notifications/initialized" {
			mark_session_initialized(store, outside, session.id, client.session_id).await?;
		}
		return Ok(None);
	};

	let reply = match method {
		"initialize" => rpc_ok(id, initialize_result(&session.protocol_version)),
		"ping" => rpc_ok(id, json!({})),
		"tools/list" => rpc_ok(id, json!({ "tools": tools::tool_definitions() })),
		"tools/call" => handle_tools_call(store, outside, client, session, id, params).await?,
		"tasks/get" => handle_tasks_get(store, outside, client, session, id, params).await?,
		"tasks/result" => handle_tasks_result(store, outside, client, session, id, params).await?,
		"tasks/list" => handle_tasks_list(store, outside, client, session, id, params).await?,
		"tasks/cancel" => handle_tasks_cancel(store, outside, client, session, id, params).await?,
		_ => rpc_err(id, -32601, format!("Method not found: {method}")),
	};
	Ok(Some(reply))
}

async fn handle_tools_call(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	session: &mut ProtocolSession,
	id: Value,
	params: Value,
) -> Result<Value> {
	let Some(name) = params.get("name").and_then(Value::as_str) else {
		return Ok(rpc_err(id, -32602, "Invalid params: missing tool name"));
	};
	let arguments = params
		.get("arguments")
		.cloned()
		.unwrap_or_else(|| json!({}));

	// MCP tasks execution extension (`params.task` on `start_task`).
	if let Some(task_meta) = params.get("task").filter(|v| v.is_object()) {
		if name != "start_task" {
			return Ok(rpc_err(
				id,
				-32602,
				format!(
					"Tool {name:?} does not support MCP task execution; only start_task supports params.task."
				),
			));
		}
		let ttl_ms = task_meta
			.get("ttl")
			.and_then(Value::as_u64)
			.unwrap_or(DEFAULT_MCP_TASK_TTL_MS)
			.clamp(1_000, 86_400_000);
		match tools::tasks::start_task(store, outside, client, arguments).await {
			Ok(started) => {
				let ws_id: WorkspaceId = serde_json::from_value(started["workspace_id"].clone())?;
				let task_id: TaskId = serde_json::from_value(started["task"]["id"].clone())?;
				let created_at: DateTime<Utc> =
					serde_json::from_value(started["task"]["created_at"].clone())?;
				let updated_at: DateTime<Utc> =
					serde_json::from_value(started["task"]["updated_at"].clone())?;
				record_mcp_task(
					store,
					outside,
					session.id,
					client.session_id,
					McpTaskRecord {
						task_id,
						workspace_id: ws_id,
						ttl_ms,
						created_at,
					},
				)
				.await?;
				return Ok(rpc_ok(
					id,
					json!({
						"task": mcp_task_object(
							task_id,
							TaskStatus::Active,
							created_at,
							updated_at,
							ttl_ms,
						)
					}),
				));
			}
			Err(err) => {
				return Ok(rpc_ok(id, tools::err_result(err)));
			}
		}
	}

	let result = tools::call_tool(store, outside, client, name, arguments).await;
	Ok(rpc_ok(id, result))
}

async fn handle_tasks_get(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	session: &ProtocolSession,
	id: Value,
	params: Value,
) -> Result<Value> {
	let Some(task_id_str) = params.get("taskId").and_then(Value::as_str) else {
		return Ok(rpc_err(id, -32602, "Missing params.taskId"));
	};
	let Some((ws_id, task_id, ttl_ms)) = lookup_mcp_task_entry(session, task_id_str) else {
		return Ok(rpc_err(id, -32602, "Unknown MCP taskId"));
	};
	if resolve_workspace(store, outside, client, Some(ws_id))
		.await
		.is_err()
	{
		return Ok(rpc_err(id, -32602, "Task Workspace is not accessible"));
	}
	let person = client.identity_id;
	match store
		.read_task(outside, ws_id, task_id, move |state, _| {
			state.access(person)?;
			let t = &state.task(task_id)?.task;
			Ok((t.status, t.created_at, t.updated_at))
		})
		.await
	{
		Ok((status, created_at, updated_at)) => Ok(rpc_ok(
			id,
			mcp_task_object(task_id, status, created_at, updated_at, ttl_ms),
		)),
		Err(err) => Ok(rpc_err(id, -32603, err.to_string())),
	}
}

async fn handle_tasks_result(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	session: &ProtocolSession,
	id: Value,
	params: Value,
) -> Result<Value> {
	let Some(task_id_str) = params.get("taskId").and_then(Value::as_str) else {
		return Ok(rpc_err(id, -32602, "Missing params.taskId"));
	};
	let Some((ws_id, task_id, _ttl_ms)) = lookup_mcp_task_entry(session, task_id_str) else {
		return Ok(rpc_err(id, -32602, "Unknown MCP taskId"));
	};
	let snapshot = match wait_snapshot(store, outside, client, Some(ws_id), task_id, None).await {
		Ok(s) => s,
		Err(err) => return Ok(rpc_ok(id, tools::err_result(err))),
	};
	let mut result = tools::ok_result(snapshot.to_wait_result(false, None));
	result["_meta"] = json!({
		"io.modelcontextprotocol/related-task": {
			"taskId": task_id.to_string(),
		}
	});
	Ok(rpc_ok(id, result))
}

async fn handle_tasks_list(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	session: &ProtocolSession,
	id: Value,
	params: Value,
) -> Result<Value> {
	let cursor = params.get("cursor").and_then(Value::as_str);
	let offset = match tools::parse_cursor(cursor) {
		Ok(n) => n,
		Err(err) => return Ok(rpc_err(id, -32602, err.message)),
	};
	let entries = session
		.state_json
		.get("mcp_tasks")
		.and_then(Value::as_object)
		.cloned()
		.unwrap_or_default();
	let mut tasks = Vec::new();
	let person = client.identity_id;
	for (_key, entry) in entries {
		let Ok(ws_id) = serde_json::from_value::<WorkspaceId>(entry["workspace_id"].clone()) else {
			continue;
		};
		let Ok(task_id) = serde_json::from_value::<TaskId>(entry["task_id"].clone()) else {
			continue;
		};
		let ttl_ms = entry["ttl"].as_u64().unwrap_or(DEFAULT_MCP_TASK_TTL_MS);
		if resolve_workspace(store, outside, client, Some(ws_id))
			.await
			.is_err()
		{
			continue;
		}
		if let Ok((status, created_at, updated_at)) = store
			.read_task(outside, ws_id, task_id, move |state, _| {
				state.access(person)?;
				let t = &state.task(task_id)?.task;
				Ok((t.status, t.created_at, t.updated_at))
			})
			.await
		{
			tasks.push((
				created_at,
				mcp_task_object(task_id, status, created_at, updated_at, ttl_ms),
			));
		}
	}
	tasks.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
	let total = tasks.len();
	let page: Vec<Value> = tasks
		.into_iter()
		.skip(offset)
		.take(tools::MAX_PAGE_SIZE)
		.map(|(_, v)| v)
		.collect();
	let next_offset = offset + page.len();
	let mut out = json!({ "tasks": page });
	if next_offset < total {
		out["nextCursor"] = json!(next_offset.to_string());
	}
	Ok(rpc_ok(id, out))
}

async fn handle_tasks_cancel(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	session: &ProtocolSession,
	id: Value,
	params: Value,
) -> Result<Value> {
	let Some(task_id_str) = params.get("taskId").and_then(Value::as_str) else {
		return Ok(rpc_err(id, -32602, "Missing params.taskId"));
	};
	let Some((ws_id, task_id, ttl_ms)) = lookup_mcp_task_entry(session, task_id_str) else {
		return Ok(rpc_err(id, -32602, "Unknown MCP taskId"));
	};
	if resolve_workspace(store, outside, client, Some(ws_id))
		.await
		.is_err()
	{
		return Ok(rpc_err(id, -32602, "Task Workspace is not accessible"));
	}
	let person = client.identity_id;
	let result = store
		.for_control()
		.transact_task(outside, ws_id, task_id, move |state, now| {
			state.access(person)?;
			if state.task(task_id)?.task.status.is_open() {
				state.stop_task(task_id, person, now)?;
			}
			let t = &state.task(task_id)?.task;
			Ok((t.status, t.created_at, t.updated_at))
		})
		.await;
	match result {
		Ok((status, created_at, updated_at)) => Ok(rpc_ok(
			id,
			mcp_task_object(task_id, status, created_at, updated_at, ttl_ms),
		)),
		Err(err) => Ok(rpc_err(id, -32603, err.to_string())),
	}
}

fn sse_message_frame(payload: &Value) -> Bytes {
	let data = serde_json::to_string(payload).unwrap_or_else(|_| "{}".into());
	Bytes::from(format!("event: message\ndata: {data}\n\n"))
}

/// Stream `wait_task` over `POST /mcp` SSE, issuing `elicitation/create` when an un-elicited
/// pending prompt appears and committing accepted answers with `McpAnswerSource::HumanDialog`.
fn stream_wait_task_with_elicitation(
	store: Store,
	client: AuthenticatedMcpClient,
	session: ProtocolSession,
	rpc_id: Value,
	args: Value,
) -> ResponseBody {
	let session_id = session.id;
	let version = session.protocol_version.clone();
	sse_response(
		session_id,
		&version,
		async_stream::stream! {
			let input: WaitTaskArgs = match serde_json::from_value(args) {
				Ok(v) => v,
				Err(err) => {
					let reply = rpc_ok(rpc_id, tools::err_result(ToolError::from(err)));
					yield Ok(Frame::data(sse_message_frame(&reply)));
					return;
				}
			};
			let after_seq = match parse_stream_cursor(input.cursor.as_deref()) {
				Ok(v) => v,
				Err(err) => {
					let reply = rpc_ok(rpc_id, tools::err_result(err));
					yield Ok(Frame::data(sse_message_frame(&reply)));
					return;
				}
			};
			let timeout_secs = input.timeout_seconds.unwrap_or(MAX_WAIT_SECONDS).min(MAX_WAIT_SECONDS);
			let deadline = Instant::now() + StdDuration::from_secs(timeout_secs);

			let s = store.clone();
			let c = client.clone();
			let initial_res = run_with_outside(move |outside| {
				Box::pin(async move {
					Ok(wait_snapshot(&s, outside, &c, input.workspace_id, input.task_id, after_seq).await)
				})
			})
			.await;
			let initial = match initial_res {
				Ok(Ok(snap)) => snap,
				Ok(Err(err)) => {
					let reply = rpc_ok(rpc_id, tools::err_result(err));
					yield Ok(Frame::data(sse_message_frame(&reply)));
					return;
				}
				Err(err) => {
					let reply = rpc_ok(rpc_id, tools::err_result(ToolError::from(err)));
					yield Ok(Frame::data(sse_message_frame(&reply)));
					return;
				}
			};

			let ws_id = initial.workspace_id;
			let baseline_seq = after_seq.unwrap_or(initial.stream_seq);
			let baseline_msgs = initial.message_count;
			let baseline_arts = initial.artifact_count;
			let mut latest = initial;
			let mut delay = StdDuration::from_millis(50);

			loop {
				// Look for an un-elicited pending prompt to present via `elicitation/create`.
				let mut chosen_prompt: Option<ElicitPrompt> = None;
				for prompt in &latest.pending_elicit {
					let key = prompt.key();
					let s = store.clone();
					let already = run_with_outside(move |outside| {
						Box::pin(async move {
							elicitation::already_elicited(&s, outside, session_id, &key).await
						})
					})
					.await
					.unwrap_or(false);
					if !already {
						chosen_prompt = Some(prompt.clone());
						break;
					}
				}

				if let Some(prompt) = chosen_prompt {
					let prompt_key = prompt.key();
					let elicit_rpc_id = format!("elicit-{}", Uuid::new_v4());
					let s = store.clone();
					let erid = elicit_rpc_id.clone();
					let pkey = prompt_key.clone();
					let csid = client.session_id;
					let registered = run_with_outside(move |outside| {
						Box::pin(async move {
							elicitation::register_pending(&s, outside, session_id, csid, &erid, &pkey).await
						})
					})
					.await
					.unwrap_or(false);

					if registered {
						// Emit server-to-client `elicitation/create` JSON-RPC request on the SSE stream.
						let elicit_req = prompt.request_json(&elicit_rpc_id);
						yield Ok(Frame::data(sse_message_frame(&elicit_req)));

						// Wait for the client's POST response in PostgreSQL (cross-replica safe).
						let mut client_response: Option<Value> = None;
						loop {
							let s = store.clone();
							let erid = elicit_rpc_id.clone();
							if let Ok(Some(resp)) = run_with_outside(move |outside| {
								Box::pin(async move {
									elicitation::poll_response(&s, outside, session_id, &erid).await
								})
							})
							.await
							{
								client_response = Some(resp);
								break;
							}
							let now = Instant::now();
							if now >= deadline {
								break;
							}
							tokio::time::sleep(StdDuration::from_millis(50).min(deadline - now)).await;
						}

						let s = store.clone();
						let erid = elicit_rpc_id.clone();
						let pkey = prompt_key.clone();
						let csid = client.session_id;
						let _ = run_with_outside(move |outside| {
							Box::pin(async move {
								elicitation::finish_elicitation(&s, outside, session_id, csid, &erid, &pkey).await
							})
						})
						.await;

						let outcome = apply_elicitation_response(
							&store,
							&client,
							ws_id,
							&prompt,
							client_response,
						)
						.await;

						// Refresh Task snapshot after applying (or declining) elicitation.
						let s = store.clone();
						let c = client.clone();
						let refreshed = run_with_outside(move |outside| {
							Box::pin(async move {
								Ok(wait_snapshot(&s, outside, &c, Some(ws_id), input.task_id, Some(baseline_seq)).await)
							})
						})
						.await;
						let final_snap = match refreshed {
							Ok(Ok(snap)) => snap,
							_ => latest,
						};
						let timed_out = outcome.get("reason").and_then(Value::as_str) == Some("timeout");
						let tool_res = tools::ok_result(final_snap.to_wait_result(timed_out, Some(outcome)));
						yield Ok(Frame::data(sse_message_frame(&rpc_ok(rpc_id, tool_res))));
						return;
					}
				}

				if latest.changed_since(baseline_seq, baseline_msgs, baseline_arts) || timeout_secs == 0 {
					let timed_out = !latest.changed_since(baseline_seq, baseline_msgs, baseline_arts);
					let tool_res = tools::ok_result(latest.to_wait_result(timed_out, None));
					yield Ok(Frame::data(sse_message_frame(&rpc_ok(rpc_id, tool_res))));
					return;
				}
				let now = Instant::now();
				if now >= deadline {
					let tool_res = tools::ok_result(latest.to_wait_result(true, None));
					yield Ok(Frame::data(sse_message_frame(&rpc_ok(rpc_id, tool_res))));
					return;
				}
				tokio::time::sleep(delay.min(deadline - now)).await;
				delay = (delay * 2).min(StdDuration::from_millis(200));

				let s = store.clone();
				let c = client.clone();
				let next = run_with_outside(move |outside| {
					Box::pin(async move {
						Ok(wait_snapshot(&s, outside, &c, Some(ws_id), input.task_id, Some(baseline_seq)).await)
					})
				})
				.await;
				match next {
					Ok(Ok(snap)) => latest = snap,
					Ok(Err(err)) => {
						let reply = rpc_ok(rpc_id, tools::err_result(err));
						yield Ok(Frame::data(sse_message_frame(&reply)));
						return;
					}
					Err(err) => {
						let reply = rpc_ok(rpc_id, tools::err_result(ToolError::from(err)));
						yield Ok(Frame::data(sse_message_frame(&reply)));
						return;
					}
				}
			}
		},
	)
}

async fn apply_elicitation_response(
	store: &Store,
	client: &AuthenticatedMcpClient,
	ws_id: WorkspaceId,
	prompt: &ElicitPrompt,
	response: Option<Value>,
) -> Value {
	let Some(envelope) = response else {
		return json!({
			"answered": false,
			"reason": "timeout",
		});
	};
	if envelope.get("error").is_some() {
		return json!({
			"answered": false,
			"reason": "client_error",
		});
	}
	let Some(result) = envelope.get("result") else {
		return json!({
			"answered": false,
			"reason": "invalid_response",
		});
	};
	let action = result
		.get("action")
		.and_then(Value::as_str)
		.unwrap_or("cancel");
	if action != "accept" {
		return json!({
			"answered": false,
			"reason": action,
		});
	}
	let content = result.get("content").cloned().unwrap_or_else(|| json!({}));

	// Re-verify live Tenant & Workspace access and commit with `McpAnswerSource::HumanDialog`.
	let s = store.clone();
	let c = client.clone();
	let prompt_clone = prompt.clone();
	let committed = run_with_outside(move |outside| {
		Box::pin(async move {
			if let Err(err) = resolve_workspace(&s, outside, &c, Some(ws_id)).await {
				return Ok(Err(err));
			}
			let res = match prompt_clone {
				ElicitPrompt::ExactCallConsent {
					consent_id, call, ..
				} => {
					let Some(approve) = content.get("approve").and_then(Value::as_bool) else {
						return Ok(Err(ToolError::new(
							"invalid_elicitation_content",
							"Expected boolean `approve` in elicitation content.",
						)));
					};
					commit_consent_decision(
						&s,
						outside,
						ws_id,
						&c,
						ConsentDecisionInput {
							consent_id,
							approve,
							call,
							answer_source: McpAnswerSource::HumanDialog,
						},
					)
					.await
				}
				ElicitPrompt::RunQuestion {
					question_message_id,
					task_id,
					..
				} => {
					let Some(answer) = content
						.get("answer")
						.and_then(Value::as_str)
						.filter(|s| !s.trim().is_empty())
					else {
						return Ok(Err(ToolError::new(
							"invalid_elicitation_content",
							"Expected non-empty string `answer` in elicitation content.",
						)));
					};
					commit_run_question_answer(
						&s,
						outside,
						ws_id,
						&c,
						RunQuestionAnswer {
							task_id,
							question_message_id,
							answer: answer.to_owned(),
							answer_source: McpAnswerSource::HumanDialog,
						},
					)
					.await
				}
				ElicitPrompt::JudgeQuestion {
					candidate_id,
					task_id,
					..
				} => {
					let kind = content
						.get("kind")
						.and_then(Value::as_str)
						.unwrap_or("information");
					let Some(answer) = content
						.get("answer")
						.and_then(Value::as_str)
						.filter(|s| !s.trim().is_empty())
					else {
						return Ok(Err(ToolError::new(
							"invalid_elicitation_content",
							"Expected non-empty string `answer` in elicitation content.",
						)));
					};
					commit_judge_question_answer(
						&s,
						outside,
						ws_id,
						&c,
						JudgeQuestionAnswer {
							task_id,
							candidate_id,
							kind: kind.to_owned(),
							answer: answer.to_owned(),
							answer_source: McpAnswerSource::HumanDialog,
						},
					)
					.await
				}
			};
			Ok(res)
		})
	})
	.await;

	match committed {
		Ok(Ok(decision)) => json!({
			"answered": true,
			"answer_source": McpAnswerSource::HumanDialog,
			"decision": decision,
		}),
		Ok(Err(err)) => json!({
			"answered": false,
			"reason": err.code,
			"message": err.message,
		}),
		Err(err) => json!({
			"answered": false,
			"reason": "commit_failed",
			"message": err.to_string(),
		}),
	}
}
