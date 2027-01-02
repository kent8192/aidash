//! MCP tool catalog, output-size capping (16 KiB), pagination (50), and dispatch (ADR 0297).

pub(super) mod collections;
pub(super) mod discovery;
pub(super) mod duties;
pub(super) mod files;
pub(super) mod memory;
pub(super) mod messages;
pub(super) mod outputs;
pub(super) mod prompts;
pub(super) mod tasks;

use super::auth::{ToolError, resolve_workspace};
use crate::{Store, identity::mcp_token::AuthenticatedMcpClient};
use aidash_application::OutsideTx;
use aidash_domain::WorkspaceId;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

pub const MAX_OUTPUT_BYTES: usize = 16 * 1024;
pub const MAX_PAGE_SIZE: usize = 50;
pub const MAX_WAIT_SECONDS: u64 = 45;
pub const MAX_UPLOAD_BYTES: usize = 256 * 1024;

/// Format a successful MCP `CallToolResult`, strictly enforcing the 16 KiB text limit.
pub fn ok_result(value: Value) -> Value {
	let text = fit_json_within_limit(value, MAX_OUTPUT_BYTES);
	json!({
		"content": [{ "type": "text", "text": text }],
		"isError": false,
	})
}

/// Format an error MCP `CallToolResult`, strictly enforcing the 16 KiB text limit.
pub fn err_result(error: ToolError) -> Value {
	let text = fit_json_within_limit(error.to_json(), MAX_OUTPUT_BYTES);
	json!({
		"content": [{ "type": "text", "text": text }],
		"isError": true,
	})
}

/// Ensure any JSON value serializes to at most `max_bytes` UTF-8 bytes.
pub fn fit_json_within_limit(value: Value, max_bytes: usize) -> String {
	let serialized = serde_json::to_string(&value).unwrap_or_else(|_| "{}".into());
	if serialized.len() <= max_bytes {
		return serialized;
	}
	// If the top-level object has string fields or arrays that overflow, compact them cleanly.
	let mut shrunk = shrink_value(value, max_bytes.saturating_sub(256));
	if let Some(obj) = shrunk.as_object_mut() {
		obj.insert("truncated".into(), Value::Bool(true));
	}
	let candidate = serde_json::to_string(&shrunk).unwrap_or_else(|_| "{}".into());
	if candidate.len() <= max_bytes {
		return candidate;
	}
	// Last-resort safe envelope within max_bytes.
	let preview_budget = max_bytes.saturating_sub(128);
	let preview = truncate_utf8(&serialized, preview_budget);
	serde_json::to_string(&json!({
		"truncated": true,
		"preview": preview,
	}))
	.unwrap_or_else(|_| r#"{"truncated":true}"#.into())
}

fn shrink_value(value: Value, budget: usize) -> Value {
	match value {
		Value::String(s) => {
			let limit = (budget / 2).max(256);
			if s.len() > limit {
				Value::String(format!("{}...", truncate_utf8(&s, limit.saturating_sub(3))))
			} else {
				Value::String(s)
			}
		}
		Value::Array(items) => {
			let mut out = Vec::new();
			let mut used = 2usize;
			for item in items {
				let item = shrink_value(item, (budget / 2).max(256));
				let len = serde_json::to_string(&item).map_or(0, |s| s.len() + 1);
				if used + len > budget && !out.is_empty() {
					break;
				}
				used += len;
				out.push(item);
			}
			Value::Array(out)
		}
		Value::Object(map) => {
			let mut out = serde_json::Map::new();
			let per_field = (budget / map.len().max(1)).max(256);
			let mut used = 2usize;
			for (k, v) in map {
				let v = shrink_value(v, per_field);
				let len = k.len() + 4 + serde_json::to_string(&v).map_or(0, |s| s.len());
				if used + len > budget && !out.is_empty() {
					continue;
				}
				used += len;
				out.insert(k, v);
			}
			Value::Object(out)
		}
		other => other,
	}
}

pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
	if s.len() <= max_bytes {
		return s;
	}
	let mut idx = max_bytes;
	while idx > 0 && !s.is_char_boundary(idx) {
		idx -= 1;
	}
	&s[..idx]
}

/// Parse an optional offset cursor string (default 0).
pub fn parse_cursor(cursor: Option<&str>) -> std::result::Result<usize, ToolError> {
	match cursor {
		None | Some("") => Ok(0),
		Some(raw) => raw
			.parse::<usize>()
			.map_err(|_| ToolError::new("invalid_cursor", format!("Invalid cursor: {raw:?}"))),
	}
}

/// Clamp page size to `1..=50` (default 50).
pub fn clamp_limit(limit: Option<usize>) -> usize {
	limit.unwrap_or(MAX_PAGE_SIZE).clamp(1, MAX_PAGE_SIZE)
}

/// Paginate a list of JSON items by `(cursor, limit <= 50)` while guaranteeing the final envelope fits <= 16 KiB.
pub fn paginate_items(
	items_key: &str,
	all_items: Vec<Value>,
	cursor: Option<&str>,
	limit: Option<usize>,
	extra: serde_json::Map<String, Value>,
) -> std::result::Result<Value, ToolError> {
	let offset = parse_cursor(cursor)?;
	let limit = clamp_limit(limit);
	let total = all_items.len();
	let mut page = Vec::new();
	// Reserve overhead for envelope fields, keys, and pagination metadata.
	let extra_bytes = serde_json::to_string(&extra).map_or(0, |s| s.len());
	let budget = MAX_OUTPUT_BYTES.saturating_sub(256 + extra_bytes + items_key.len());
	let mut used = 2usize;
	let mut consumed = 0usize;

	for item in all_items.into_iter().skip(offset).take(limit) {
		let item_len = serde_json::to_string(&item).map_or(0, |s| s.len() + 1);
		if used + item_len > budget {
			if page.is_empty() {
				// Always advance at least one item by shrinking oversized single entries cleanly.
				let shrunk = shrink_value(item, budget.saturating_sub(64));
				page.push(shrunk);
				consumed += 1;
			}
			break;
		}
		used += item_len;
		page.push(item);
		consumed += 1;
	}

	let next_offset = offset + consumed;
	let has_more = next_offset < total;
	let mut out = extra;
	out.insert(items_key.into(), Value::Array(page));
	out.insert("total".into(), json!(total));
	out.insert("has_more".into(), json!(has_more));
	out.insert(
		"next_cursor".into(),
		if has_more {
			json!(next_offset.to_string())
		} else {
			Value::Null
		},
	);
	Ok(Value::Object(out))
}

/// Slice raw bytes from `offset` so the returned JSON object (metadata + UTF-8 or base64 content) fits strictly <= 16 KiB.
pub fn slice_bytes_response(
	bytes: &[u8],
	offset: usize,
	max_bytes: Option<usize>,
	mut meta: serde_json::Map<String, Value>,
) -> std::result::Result<Value, ToolError> {
	let total_bytes = bytes.len();
	if offset > total_bytes {
		return Err(ToolError::new(
			"invalid_cursor",
			format!("Offset {offset} exceeds total length {total_bytes}"),
		));
	}
	let meta_overhead = serde_json::to_string(&meta).map_or(0, |s| s.len()) + 256;
	let remaining = &bytes[offset..];

	// Try UTF-8 text when the entire payload is valid UTF-8.
	if let Ok(full_text) = std::str::from_utf8(bytes) {
		// Ensure offset lands on a valid UTF-8 char boundary when possible.
		if full_text.is_char_boundary(offset) {
			let rest = &full_text[offset..];
			let max_encoded = MAX_OUTPUT_BYTES.saturating_sub(meta_overhead);
			// JSON escaping can expand strings (quotes, newlines, unicode); shrink slice until serialized fits.
			let initial = max_bytes
				.unwrap_or(12 * 1024)
				.min(max_encoded)
				.min(rest.len());
			let mut end = initial;
			while end > 0 && !rest.is_char_boundary(end) {
				end -= 1;
			}
			let mut chunk = &rest[..end];
			while !chunk.is_empty() {
				let encoded_len = serde_json::to_string(chunk).map_or(usize::MAX, |s| s.len());
				if encoded_len <= max_encoded {
					break;
				}
				end = (end * 3 / 4).min(end.saturating_sub(1));
				while end > 0 && !rest.is_char_boundary(end) {
					end -= 1;
				}
				chunk = &rest[..end];
			}
			let bytes_returned = chunk.len();
			let next_offset = offset + bytes_returned;
			let has_more = next_offset < total_bytes;
			meta.insert("encoding".into(), json!("utf-8"));
			meta.insert("content".into(), json!(chunk));
			meta.insert("offset".into(), json!(offset));
			meta.insert("bytes_returned".into(), json!(bytes_returned));
			meta.insert("total_bytes".into(), json!(total_bytes));
			meta.insert("has_more".into(), json!(has_more));
			meta.insert(
				"next_cursor".into(),
				if has_more {
					json!(next_offset.to_string())
				} else {
					Value::Null
				},
			);
			return Ok(Value::Object(meta));
		}
	}

	// Fallback: binary or non-char-boundary offset -> base64.
	let max_b64 = MAX_OUTPUT_BYTES.saturating_sub(meta_overhead);
	let max_raw = ((max_b64 / 4) * 3).min(9 * 1024);
	let take = max_bytes
		.unwrap_or(max_raw)
		.min(max_raw)
		.min(remaining.len());
	let chunk = &remaining[..take];
	let encoded = STANDARD.encode(chunk);
	let next_offset = offset + take;
	let has_more = next_offset < total_bytes;
	meta.insert("encoding".into(), json!("base64"));
	meta.insert("content".into(), json!(encoded));
	meta.insert("offset".into(), json!(offset));
	meta.insert("bytes_returned".into(), json!(take));
	meta.insert("total_bytes".into(), json!(total_bytes));
	meta.insert("has_more".into(), json!(has_more));
	meta.insert(
		"next_cursor".into(),
		if has_more {
			json!(next_offset.to_string())
		} else {
			Value::Null
		},
	);
	Ok(Value::Object(meta))
}

/// Parse an optional `workspace_id` argument and resolve it against live permitted joined Workspaces.
pub async fn resolve_arg_workspace(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	workspace_id: Option<WorkspaceId>,
) -> std::result::Result<super::auth::AccessibleWorkspace, ToolError> {
	resolve_workspace(store, outside, client, workspace_id).await
}

/// Parse either `offset` (integer) or `cursor` (numeric string) into a byte offset.
pub fn parse_offset(
	offset: Option<usize>,
	cursor: Option<&str>,
) -> std::result::Result<usize, ToolError> {
	if let Some(offset) = offset {
		return Ok(offset);
	}
	parse_cursor(cursor)
}

/// Dispatch a non-streaming MCP `tools/call`.
pub async fn call_tool(
	store: &Store,
	outside: &mut OutsideTx,
	client: &AuthenticatedMcpClient,
	name: &str,
	arguments: Value,
) -> Value {
	let args = if arguments.is_null() {
		json!({})
	} else {
		arguments
	};
	let outcome = match name {
		// Discovery
		"list_workspaces" => discovery::list_workspaces(store, outside, client, args).await,
		"list_agents" => discovery::list_agents(store, outside, client, args).await,
		"get_agent" => discovery::get_agent(store, outside, client, args).await,
		// Workspace files
		"list_workspace_files" => files::list_workspace_files(store, outside, client, args).await,
		"read_workspace_file" => files::read_workspace_file(store, outside, client, args).await,
		"upload_workspace_file" => files::upload_workspace_file(store, outside, client, args).await,
		// Shared Tasks & Run control
		"list_tasks" => tasks::list_tasks(store, outside, client, args).await,
		"get_task" => tasks::get_task(store, outside, client, args).await,
		"start_task" => tasks::start_task(store, outside, client, args).await,
		"wait_task" => tasks::wait_task(store, outside, client, args).await,
		"stop_task" => tasks::stop_task(store, outside, client, args).await,
		"revise_goal" => tasks::revise_goal(store, outside, client, args).await,
		"continue_task" => tasks::continue_task(store, outside, client, args).await,
		"decide_task_proposal" => tasks::decide_task_proposal(store, outside, client, args).await,
		"stop_run" => tasks::stop_run(store, outside, client, args).await,
		"redo_run" => tasks::redo_run(store, outside, client, args).await,
		// Messages & Board
		"get_messages" => messages::get_messages(store, outside, client, args).await,
		"post_message" => messages::post_message(store, outside, client, args).await,
		// Outputs & Inspection
		"list_artifacts" => outputs::list_artifacts(store, outside, client, args).await,
		"read_artifact" => outputs::read_artifact(store, outside, client, args).await,
		"get_timeline" => outputs::get_timeline(store, outside, client, args).await,
		"get_run_activity" => outputs::get_run_activity(store, outside, client, args).await,
		"get_usage" => outputs::get_usage(store, outside, client, args).await,
		// Pending Prompts & Proxy Decisions
		"list_pending" => prompts::list_pending(store, outside, client, args).await,
		"decide_consent" => prompts::decide_consent(store, outside, client, args).await,
		"answer_question" => prompts::answer_question(store, outside, client, args).await,
		// Workspace Memory
		"list_memory_notes" => memory::list_memory_notes(store, outside, client, args).await,
		"search_memory" => memory::search_memory(store, outside, client, args).await,
		"get_memory_note" => memory::get_memory_note(store, outside, client, args).await,
		"create_memory_note" => memory::create_memory_note(store, outside, client, args).await,
		"update_memory_note" => memory::update_memory_note(store, outside, client, args).await,
		"delete_memory_note" => memory::delete_memory_note(store, outside, client, args).await,
		// Collections
		"list_collections" => collections::list_collections(store, outside, client, args).await,
		"create_collection" => collections::create_collection(store, outside, client, args).await,
		"set_collection_rules" => {
			collections::set_collection_rules(store, outside, client, args).await
		}
		"query_records" => collections::query_records(store, outside, client, args).await,
		"write_records" => collections::write_records(store, outside, client, args).await,
		// Duties (draft & stop only; enable/takeover/advance-consents are intentionally omitted)
		"list_duties" => duties::list_duties(store, outside, client, args).await,
		"get_duty" => duties::get_duty(store, outside, client, args).await,
		"draft_duty" => duties::draft_duty(store, outside, client, args).await,
		"stop_duty" => duties::stop_duty(store, outside, client, args).await,
		_ => Err(ToolError::new(
			"unknown_tool",
			format!("Unknown MCP tool: {name}"),
		)),
	};
	match outcome {
		Ok(value) => ok_result(value),
		Err(error) => err_result(error),
	}
}

/// Complete MCP tool catalog returned by `tools/list`.
pub fn tool_definitions() -> Vec<Value> {
	let ws_prop = || {
		json!({
			"type": "string",
			"format": "uuid",
			"description": "Target Workspace UUID. Optional when only one joined Workspace is accessible."
		})
	};
	let cursor_prop = || {
		json!({
			"type": "string",
			"description": "Opaque continuation cursor from a previous response."
		})
	};
	let limit_prop = || {
		json!({
			"type": "integer",
			"minimum": 1,
			"maximum": 50,
			"description": "Maximum number of items to return (default and max 50)."
		})
	};

	vec![
		// Discovery
		json!({
			"name": "list_workspaces",
			"description": "List joined Workspaces accessible within this MCP session's permitted Tenants.",
			"inputSchema": {
				"type": "object",
				"properties": { "cursor": cursor_prop(), "limit": limit_prop() },
				"additionalProperties": false
			}
		}),
		json!({
			"name": "list_agents",
			"description": "List usable Agents offered in a Workspace (excludes Tenant Configurator).",
			"inputSchema": {
				"type": "object",
				"properties": { "workspace_id": ws_prop(), "cursor": cursor_prop(), "limit": limit_prop() },
				"additionalProperties": false
			}
		}),
		json!({
			"name": "get_agent",
			"description": "Get details and instructions for one usable Agent offered in a Workspace.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"agent_id": { "type": "string" },
					"agent_version": { "type": "string" }
				},
				"required": ["agent_id"],
				"additionalProperties": false
			}
		}),
		// Workspace files
		json!({
			"name": "list_workspace_files",
			"description": "List current Workspace input files.",
			"inputSchema": {
				"type": "object",
				"properties": { "workspace_id": ws_prop(), "cursor": cursor_prop(), "limit": limit_prop() },
				"additionalProperties": false
			}
		}),
		json!({
			"name": "read_workspace_file",
			"description": "Read a Workspace file chunk (<= 16 KiB per call) using offset or cursor.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"file_id": { "type": "string", "format": "uuid" },
					"version": { "type": "integer", "minimum": 1 },
					"offset": { "type": "integer", "minimum": 0 },
					"cursor": cursor_prop(),
					"max_bytes": { "type": "integer", "minimum": 1, "maximum": 16384 }
				},
				"required": ["file_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "upload_workspace_file",
			"description": "Upload and publish a Workspace input file (up to 256 KiB per call).",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"path": { "type": "string", "description": "Workspace file path (e.g. inputs/brief.md)." },
					"content": { "type": "string", "description": "UTF-8 text or base64-encoded bytes." },
					"encoding": { "type": "string", "enum": ["utf-8", "base64"] },
					"media_type": { "type": "string" },
					"expected_version": { "type": "integer", "minimum": 1 }
				},
				"required": ["path", "content"],
				"additionalProperties": false
			}
		}),
		// Shared Tasks & Run control
		json!({
			"name": "list_tasks",
			"description": "List Shared Tasks in a Workspace.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"status": { "type": "string" },
					"cursor": cursor_prop(),
					"limit": limit_prop()
				},
				"additionalProperties": false
			}
		}),
		json!({
			"name": "get_task",
			"description": "Read one Shared Task with its Goal revisions, Runs, and adopted Deliverable.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" }
				},
				"required": ["task_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "start_task",
			"description": "Start a new Shared Task in a Workspace. Supports MCP tasks execution.",
			"execution": { "taskSupport": "optional" },
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"request": { "type": "string", "description": "Goal text for the Shared Task." },
					"title": { "type": "string" },
					"agents": {
						"type": "array",
						"items": {
							"type": "object",
							"properties": {
								"agent_id": { "type": "string" },
								"agent_version": { "type": "string" }
							},
							"required": ["agent_id", "agent_version"]
						}
					},
					"input_file_ids": { "type": "array", "items": { "type": "string", "format": "uuid" } },
					"case_keys": { "type": "array", "items": { "type": "string" } },
					"initial_participants": { "type": "integer", "minimum": 1 },
					"max_concurrency": { "type": "integer", "minimum": 1 },
					"max_judgment_attempts": { "type": "integer", "minimum": 1 },
					"max_all_retired_review_rounds": { "type": "integer", "minimum": 0 },
					"base_image": { "type": "string" }
				},
				"required": ["request"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "wait_task",
			"description": "Wait up to 45 seconds for Task changes, new messages, artifacts, or pending prompts.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"cursor": { "type": "string", "description": "stream_seq cursor from a prior wait_task or get_task." },
					"timeout_seconds": { "type": "integer", "minimum": 0, "maximum": 45 }
				},
				"required": ["task_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "stop_task",
			"description": "Stop an open Shared Task.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" }
				},
				"required": ["task_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "revise_goal",
			"description": "Create a new Goal revision on an open Shared Task.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"text": { "type": "string" },
					"expected_revision": { "type": "integer", "minimum": 1 }
				},
				"required": ["task_id", "text", "expected_revision"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "continue_task",
			"description": "Allow a WaitingForHuman Task to continue with additional judgment attempts or review rounds.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"judgment_attempts": { "type": "integer", "minimum": 0 },
					"review_rounds": { "type": "integer", "minimum": 0 }
				},
				"required": ["task_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "decide_task_proposal",
			"description": "Decline or accept a pending Task proposal to start a new Shared Task.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"proposal_id": { "type": "string", "format": "uuid" },
					"decline": { "type": "boolean" },
					"title": { "type": "string" },
					"request": { "type": "string" },
					"agents": { "type": "array", "items": { "type": "object" } },
					"input_file_ids": { "type": "array", "items": { "type": "string", "format": "uuid" } },
					"case_keys": { "type": "array", "items": { "type": "string" } },
					"initial_participants": { "type": "integer", "minimum": 1 },
					"max_concurrency": { "type": "integer", "minimum": 1 },
					"max_judgment_attempts": { "type": "integer", "minimum": 1 },
					"max_all_retired_review_rounds": { "type": "integer", "minimum": 0 },
					"base_image": { "type": "string" }
				},
				"required": ["task_id", "proposal_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "stop_run",
			"description": "Stop one Run of a Shared Task.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"run_id": { "type": "string", "format": "uuid" }
				},
				"required": ["task_id", "run_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "redo_run",
			"description": "Stop one Run of a Shared Task and start a replacement Run.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"run_id": { "type": "string", "format": "uuid" }
				},
				"required": ["task_id", "run_id"],
				"additionalProperties": false
			}
		}),
		// Messages & Board
		json!({
			"name": "get_messages",
			"description": "Read Task conversation thread or structured Board entries.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"view": { "type": "string", "enum": ["thread", "board"] },
					"cursor": cursor_prop(),
					"limit": limit_prop()
				},
				"required": ["task_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "post_message",
			"description": "Post a follow-up Message to an open Shared Task (refuses ended Tasks).",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"body": { "type": "string" },
					"recipient_run_ids": { "type": "array", "items": { "type": "string", "format": "uuid" } },
					"priority": { "type": "string", "enum": ["normal", "high", "urgent"] },
					"reason": { "type": "string" },
					"reply_to_id": { "type": "string", "format": "uuid" },
					"board_kind": { "type": "string" },
					"artifact_refs": { "type": "array", "items": { "type": "object" } }
				},
				"required": ["task_id", "body"],
				"additionalProperties": false
			}
		}),
		// Outputs & Inspection
		json!({
			"name": "list_artifacts",
			"description": "List published non-withdrawn Artifacts and adopted Deliverables of a Task.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"cursor": cursor_prop(),
					"limit": limit_prop()
				},
				"required": ["task_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "read_artifact",
			"description": "Read a published Artifact version chunk (<= 16 KiB per call) with offset or cursor.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"artifact_id": { "type": "string", "format": "uuid" },
					"version": { "type": "integer", "minimum": 1 },
					"offset": { "type": "integer", "minimum": 0 },
					"cursor": cursor_prop(),
					"max_bytes": { "type": "integer", "minimum": 1, "maximum": 16384 }
				},
				"required": ["artifact_id", "version"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "get_timeline",
			"description": "Read the paginated timeline of a Shared Task (activities, claims, candidates, judgments).",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"cursor": cursor_prop(),
					"limit": limit_prop()
				},
				"required": ["task_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "get_run_activity",
			"description": "Read details of one Run Activity step (respects 30-day expiry and withdrawn sources, <= 16 KiB).",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"activity_id": { "type": "string", "format": "uuid" },
					"offset": { "type": "integer", "minimum": 0 },
					"cursor": cursor_prop(),
					"max_bytes": { "type": "integer", "minimum": 1, "maximum": 16384 }
				},
				"required": ["task_id", "activity_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "get_usage",
			"description": "Read Workspace and Task Spending.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" }
				},
				"additionalProperties": false
			}
		}),
		// Pending Prompts & Proxy Decisions
		json!({
			"name": "list_pending",
			"description": "List authorized pending Exact-call consents, Participant Run questions, and Goal judge NeedsHuman questions with verbatim notices.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"cursor": cursor_prop(),
					"limit": limit_prop()
				},
				"additionalProperties": false
			}
		}),
		json!({
			"name": "decide_consent",
			"description": "Approve or deny one pending Exact-call consent bound to an exact call.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"consent_id": { "type": "string", "format": "uuid" },
					"approve": { "type": "boolean" },
					"call": {
						"type": "object",
						"properties": {
							"connection_id": { "type": "string", "format": "uuid" },
							"destination": { "type": "string" },
							"operation": { "type": "string" },
							"target": { "type": "string" },
							"arguments_sha256": { "type": "string" }
						},
						"required": ["connection_id", "destination", "operation", "target", "arguments_sha256"]
					}
				},
				"required": ["consent_id", "approve", "call"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "answer_question",
			"description": "Answer a waiting Participant Run question (question_message_id) or Goal judge NeedsHuman question (candidate_id + kind).",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"task_id": { "type": "string", "format": "uuid" },
					"answer": { "type": "string" },
					"question_message_id": { "type": "string", "format": "uuid" },
					"candidate_id": { "type": "string", "format": "uuid" },
					"kind": { "type": "string", "enum": ["information", "preference"] }
				},
				"required": ["task_id", "answer"],
				"additionalProperties": false
			}
		}),
		// Workspace Memory
		json!({
			"name": "list_memory_notes",
			"description": "List readable Workspace Memory notes.",
			"inputSchema": {
				"type": "object",
				"properties": { "workspace_id": ws_prop(), "cursor": cursor_prop(), "limit": limit_prop() },
				"additionalProperties": false
			}
		}),
		json!({
			"name": "search_memory",
			"description": "Search Workspace Memory notes by query and tags.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"query": { "type": "string" },
					"tags": { "type": "array", "items": { "type": "string" } },
					"limit": { "type": "integer", "minimum": 1, "maximum": 20 }
				},
				"additionalProperties": false
			}
		}),
		json!({
			"name": "get_memory_note",
			"description": "Read one Workspace Memory note by ID.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"note_id": { "type": "string", "format": "uuid" }
				},
				"required": ["note_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "create_memory_note",
			"description": "Create a Workspace Memory note.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"title": { "type": "string" },
					"body": { "type": "string" },
					"tags": { "type": "array", "items": { "type": "string" } }
				},
				"required": ["title", "body"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "update_memory_note",
			"description": "Update a Workspace Memory note using optimistic concurrency (expected_revision).",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"note_id": { "type": "string", "format": "uuid" },
					"expected_revision": { "type": "integer", "minimum": 1 },
					"title": { "type": "string" },
					"body": { "type": "string" },
					"tags": { "type": "array", "items": { "type": "string" } }
				},
				"required": ["note_id", "expected_revision"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "delete_memory_note",
			"description": "Delete a Workspace Memory note using optimistic concurrency (expected_revision).",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"note_id": { "type": "string", "format": "uuid" },
					"expected_revision": { "type": "integer", "minimum": 1 }
				},
				"required": ["note_id", "expected_revision"],
				"additionalProperties": false
			}
		}),
		// Collections
		json!({
			"name": "list_collections",
			"description": "List active Collections and their rules in a Workspace.",
			"inputSchema": {
				"type": "object",
				"properties": { "workspace_id": ws_prop(), "cursor": cursor_prop(), "limit": limit_prop() },
				"additionalProperties": false
			}
		}),
		json!({
			"name": "create_collection",
			"description": "Create a new Collection in a Workspace.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"name": { "type": "string", "description": "Collection slug (1..=128 lowercase ASCII)." },
					"slug": { "type": "string", "description": "Alias for name." },
					"label": { "type": "string" },
					"retention_days": { "type": "integer", "minimum": 1 }
				},
				"additionalProperties": false
			}
		}),
		json!({
			"name": "set_collection_rules",
			"description": "Add, remove, or check violations of Collection rules.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"collection": { "type": "string" },
					"action": { "type": "string", "enum": ["add", "remove", "list_violations"] },
					"field_path": { "type": "string" },
					"rule_kind": { "type": "string", "enum": ["unique", "required", "type", "reference"] },
					"value_type": { "type": "string", "enum": ["text", "integer", "number", "boolean", "datetime"] },
					"target_collection": { "type": "string" },
					"rule_id": { "type": "string", "format": "uuid" }
				},
				"required": ["collection", "action"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "query_records",
			"description": "Query, filter, sort, or aggregate records in a Collection.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"collection": { "type": "string" },
					"filter": { "type": "object" },
					"sort": { "type": "array", "items": { "type": "object" } },
					"limit": limit_prop(),
					"offset": { "type": "integer", "minimum": 0 },
					"cursor": cursor_prop(),
					"include_deleted": { "type": "boolean" },
					"include_references": { "type": "array", "items": { "type": "string" } },
					"group_by": { "type": "array", "items": { "type": "object" } },
					"aggregates": { "type": "array", "items": { "type": "object" } },
					"record_id": { "type": "string", "format": "uuid" },
					"versions_of": { "type": "string", "format": "uuid" }
				},
				"required": ["collection"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "write_records",
			"description": "Insert, update, delete, restore, or batch-mutate Collection records with expected_version and idempotency_key.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"idempotency_key": { "type": "string" },
					"op": { "type": "string", "enum": ["insert", "update", "delete", "restore", "batch"] },
					"collection": { "type": "string" },
					"id": { "type": "string", "format": "uuid" },
					"expected_version": { "type": "integer", "minimum": 1 },
					"data": { "type": "object" },
					"patch": { "type": "object" },
					"operations": { "type": "array", "items": { "type": "object" } },
					"evidence": { "type": "array", "items": { "type": "object" } }
				},
				"required": ["idempotency_key", "op", "collection"],
				"additionalProperties": false
			}
		}),
		// Duties (draft & stop only)
		json!({
			"name": "list_duties",
			"description": "List Duties in a Workspace.",
			"inputSchema": {
				"type": "object",
				"properties": { "workspace_id": ws_prop(), "cursor": cursor_prop(), "limit": limit_prop() },
				"additionalProperties": false
			}
		}),
		json!({
			"name": "get_duty",
			"description": "Read one Duty in a Workspace (never exposes webhook signing secrets).",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"duty_id": { "type": "string", "format": "uuid" }
				},
				"required": ["duty_id"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "draft_duty",
			"description": "Create a Draft Duty in a Workspace (enabling a Duty requires the dashboard).",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"definition": { "type": "object", "description": "Duty Definition object (title, goal, trigger, roster, initial_participants, ...)." }
				},
				"required": ["definition"],
				"additionalProperties": false
			}
		}),
		json!({
			"name": "stop_duty",
			"description": "Stop a Duty in a Workspace.",
			"inputSchema": {
				"type": "object",
				"properties": {
					"workspace_id": ws_prop(),
					"duty_id": { "type": "string", "format": "uuid" }
				},
				"required": ["duty_id"],
				"additionalProperties": false
			}
		}),
	]
}
