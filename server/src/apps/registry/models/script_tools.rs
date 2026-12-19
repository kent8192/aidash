//! Reinhardt ORM models for Script tool persistence (#1657).
//!
//! Field definitions match `registry/0132_script_tools.rs` and
//! `registry/0134_script_tools_state.rs`.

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
	#[field(field_type = "text")]
	pub bundle_blob_ref: String,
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
	pub image_digest: String,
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
