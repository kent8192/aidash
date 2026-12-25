//! Reinhardt ORM models for Script tool persistence (#1657).
//!
//! Field definitions match `registry/0138_script_tools.rs` and
//! `registry/0140_script_tools_state.rs`, and for data flows
//! `registry/0143_script_tool_flows.rs`.

use chrono::{DateTime, Utc};
use reinhardt::db::orm::Json;
use reinhardt::model;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Pinned dependency lock bundle for a Script tool version.
#[model(app_label = "registry", table_name = "script_tool_dependencies")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScriptToolDependencyRow {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true, field_type = "text")]
	pub tool_id: String,
	#[field(primary_key = true, field_type = "text")]
	pub tool_version: String,
	#[field(primary_key = true, field_type = "text")]
	pub ecosystem: String,
	#[field(field_type = "text")]
	pub lock_digest: String,
	/// The stored bundle, a `core_blobs` digest.
	#[field(field_type = "text")]
	pub digest: String,
	#[field]
	pub created_at: DateTime<Utc>,
}

/// Deterministic example test receipt recorded for a Script tool version.
#[model(app_label = "registry", table_name = "script_tool_tests")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScriptToolTestRow {
	#[field(primary_key = true, field_type = "text")]
	pub tenant: String,
	#[field(primary_key = true, field_type = "text")]
	pub tool_id: String,
	#[field(primary_key = true, field_type = "text")]
	pub tool_version: String,
	#[field(primary_key = true, field_type = "text")]
	pub name: String,
	#[field]
	pub passed: bool,
	#[field(field_type = "text", null = true)]
	pub output_digest: Option<String>,
	#[field(field_type = "text", null = true)]
	pub error: Option<String>,
	#[field(field_type = "text")]
	pub image_digest: String,
	#[field]
	pub ran_at: DateTime<Utc>,
}

/// Audit record for one Script tool invocation.
#[model(app_label = "registry", table_name = "script_tool_invocations")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScriptToolInvocationRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	#[field(field_type = "text")]
	pub tool_id: String,
	#[field(field_type = "text")]
	pub tool_version: String,
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(null = true)]
	pub task_id: Option<Uuid>,
	#[field(null = true)]
	pub duty_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub caller_kind: String,
	#[field(field_type = "text")]
	pub caller_subject: String,
	/// Whose idempotency keys these are: a Duty, a Run or a person.
	#[field(field_type = "text")]
	pub caller_scope: String,
	/// The Script tool call that made this one.
	#[field(null = true)]
	pub parent_invocation_id: Option<Uuid>,
	#[field]
	pub input: Json<Value>,
	#[field(field_type = "text")]
	pub request_digest: String,
	#[field(null = true)]
	pub output: Option<Json<Value>>,
	/// When its command first went to the Runner.
	#[field(null = true)]
	pub dispatched_at: Option<DateTime<Utc>>,
	/// The image the Runner reported; empty until the command ended.
	#[field(field_type = "text", null = true)]
	pub image_digest: Option<String>,
	#[field(field_type = "text", null = true)]
	pub idempotency_key: Option<String>,
	#[field(field_type = "text")]
	pub replay: String,
	#[field(field_type = "text")]
	pub status: String,
	#[field(field_type = "text", null = true)]
	pub error: Option<String>,
	#[field]
	pub logs: Json<Value>,
	#[field]
	pub started_at: DateTime<Utc>,
	#[field(null = true)]
	pub ended_at: Option<DateTime<Utc>>,
}

/// A child Agent Task that a Script tool or an app started.
#[model(app_label = "registry", table_name = "script_tool_agent_calls")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScriptToolAgentCallRow {
	#[field(primary_key = true)]
	pub task_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	#[field(field_type = "text")]
	pub node: String,
	/// The Run the Task was given to; empty while no Agent has it.
	#[field(null = true)]
	pub run_id: Option<Uuid>,
	#[field(null = true)]
	pub parent_invocation_id: Option<Uuid>,
	/// The Task whose work includes the call. A Generated Agent made for it
	/// stays until this Task ends.
	#[field(null = true)]
	pub caller_task_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub caller_subject: String,
	/// The Generation Policy and draft the call asked for.
	#[field(field_type = "text", null = true)]
	pub draft_digest: Option<String>,
	/// All that was asked, so that a key names one request.
	#[field(field_type = "text")]
	pub request_digest: String,
	#[field(null = true)]
	pub output_schema: Option<Json<Value>>,
	/// The key `agent.completed` carries for a detached call.
	#[field(field_type = "text", null = true)]
	pub event_key: Option<String>,
	/// The call goes on after the script that started it ended.
	#[field]
	pub detached: bool,
	/// When its caller stopped waiting. No Agent starts on the Task after it.
	#[field(null = true)]
	pub stopped_at: Option<DateTime<Utc>>,
	#[field]
	pub created_at: DateTime<Utc>,
}

/// A data flow a Tenant Administrator approved for one tool version in one Node
/// (#1657 d7). What it reads is what the version declares for the target.
#[model(app_label = "registry", table_name = "script_tool_flows")]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScriptToolFlowRow {
	#[field(primary_key = true)]
	pub id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	/// The Node the tool's Run works in.
	#[field(field_type = "text")]
	pub node: String,
	#[field(field_type = "text")]
	pub tool_id: String,
	#[field(field_type = "text")]
	pub tool_version: String,
	/// The Node the data comes from, or `tenant`.
	#[field(field_type = "text")]
	pub source: String,
	/// The declared target, as `FlowTarget` writes it.
	#[field(field_type = "text")]
	pub target: String,
	/// The Collection a `collection:` target named when it was approved.
	#[field(null = true)]
	pub collection_id: Option<Uuid>,
	#[field(field_type = "text")]
	pub approved_by: String,
	#[field]
	pub approved_at: DateTime<Utc>,
	#[field(field_type = "text", null = true)]
	pub withdrawn_by: Option<String>,
	/// The approval holds while this is empty.
	#[field(null = true)]
	pub withdrawn_at: Option<DateTime<Utc>>,
}
